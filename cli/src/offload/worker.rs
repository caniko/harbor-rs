//! Container-side worker monotonic snapshot reconstructor, sticky volume
//! affinity/invalidation manager, and clean credential-free dev-shell environment
//! builder (`harbor_rs::offload::worker`, §4.2).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use filetime::{FileTime, set_file_mtime};
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::offload::snapshot::{forbidden_path_reason, validate_manifest_symlink_graph};
use crate::offload::wire::{
    SourceEntryKind, SourceManifestEntry, compute_manifest_digest, sha256_hex,
};

/// Minimum monotonic mtime step (1 ms in nanoseconds) applied to modified/new files
/// so Cargo `.fingerprint` always observes modified files & `build.rs` inputs as newer
/// than the previous build regardless of client/worker clock skew or NTP rollbacks.
pub const MONOTONIC_MTIME_STEP_NS: u128 = 1_000_000;

/// Schema version for `/state/manifest.json`.
pub const WORKER_STATE_SCHEMA_VERSION: u32 = 1;

/// Clock abstraction enabling deterministic tests of NTP backward jumps and client skew.
pub trait WorkerClock {
    /// Return current worker wall-clock timestamp in nanoseconds since UNIX epoch.
    fn now_unix_nanos(&self) -> u128;
}

/// Default production worker clock backed by the worker container's own `SystemTime`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemWorkerClock;

impl WorkerClock for SystemWorkerClock {
    fn now_unix_nanos(&self) -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    }
}

/// Sticky volume affinity routing key per §4.2 (source digest is excluded from routing,
/// but [`WorkerReconstructor`] resets writable sticky state whenever the authenticated
/// prior handoff's source manifest digest changes so an untrusted build script cannot
/// leave poisoned artifacts in `/state/target` across source revisions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StickyVolumeKey {
    pub trust: String,
    pub owner: String,
    pub canonical_repo_id: String,
    pub worktree_id: String,
    pub system: String,
    pub target_triple: String,
    pub toolchain_dev_shell_digest: String,
    pub lock_digests: BTreeMap<String, String>,
    pub projected_config_digest: String,
    pub profile: String,
    pub features: Vec<String>,
}

impl StickyVolumeKey {
    /// Deterministic SHA-256 digest identifying this sticky volume slot.
    #[must_use]
    pub fn affinity_digest(&self) -> String {
        let mut features = self.features.clone();
        features.sort();
        features.dedup();
        let canonical = serde_json::json!({
            "trust": self.trust,
            "owner": self.owner,
            "canonicalRepoId": self.canonical_repo_id,
            "worktreeId": self.worktree_id,
            "system": self.system,
            "targetTriple": self.target_triple,
            "toolchainDevShellDigest": self.toolchain_dev_shell_digest,
            "lockDigests": self.lock_digests,
            "projectedConfigDigest": self.projected_config_digest,
            "profile": self.profile,
            "features": features,
        });
        sha256_hex(canonical.to_string().as_bytes())
    }
}

/// Fenced exclusive lease metadata governing writes to `/workspace/<repo>` and `/state/*`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerLease {
    pub claim_id: String,
    pub generation: u64,
    pub pod_uid: String,
    pub branch_id: Option<String>,
}

/// Per-file tracking state persisted inside `/state/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackedWorkerFile {
    pub kind: SourceEntryKind,
    pub executable: bool,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_target: Option<String>,
    pub mtime_ns: u128,
}

/// Persistent worker state stored atomically at `/state/manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerManifestState {
    pub schema_version: u32,
    /// `false` while a snapshot apply is in flight; `true` only after clean activation.
    pub active: bool,
    /// `true` only after the previous build cleanly completed via [`WorkerReconstructor::record_build_completed_verified`].
    ///
    /// Persisted state inside job-writable storage is never trusted on its own across worker
    /// restarts: reuse also requires a matching control-plane [`AuthenticatedHandoff`].
    #[serde(default)]
    pub clean_handoff: bool,
    pub lease: WorkerLease,
    pub affinity_digest: String,
    pub manifest_digest: String,
    /// High-water worker monotonic timestamp (ns) across all applied files & completed builds.
    pub last_build_mtime_ns: u128,
    pub files: BTreeMap<String, TrackedWorkerFile>,
    /// Canonical SHA-256 digest over this completed handoff state (present only after clean completion).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_digest: Option<String>,
}

impl WorkerManifestState {
    /// Deterministic SHA-256 digest binding lease identity, affinity, manifest, monotonic
    /// high-water mtime, and tracked files for out-of-band clean handoff verification.
    #[must_use]
    pub fn canonical_handoff_digest(&self) -> String {
        let canonical = serde_json::json!({
            "schemaVersion": self.schema_version,
            "active": self.active,
            "cleanHandoff": self.clean_handoff,
            "lease": self.lease,
            "affinityDigest": self.affinity_digest,
            "manifestDigest": self.manifest_digest,
            "lastBuildMtimeNs": self.last_build_mtime_ns,
            "files": self.files,
        });
        sha256_hex(canonical.to_string().as_bytes())
    }
}

/// Control-plane attestation of the immediately preceding cleanly completed lease on a
/// sticky volume, delivered outside job-writable storage (for example in the read-only
/// projected worker `request.json` generated by the gateway).
///
/// The control plane MUST populate identity and scope fields (`claim_id`, `generation`,
/// `pod_uid`, `trust`, `owner`, `canonical_repo_id`, `worktree_id`, `branch_id`,
/// `manifest_digest`) from its own immutable lease ledger — never from worker-submitted
/// `reportJson` — and MUST only supply a handoff after observing clean container
/// completion without crash/SIGKILL/OOM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticatedHandoff {
    pub claim_id: String,
    pub generation: u64,
    pub pod_uid: String,
    pub trust: String,
    pub owner: String,
    pub canonical_repo_id: String,
    pub worktree_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
    pub affinity_digest: String,
    pub manifest_digest: String,
    pub handoff_digest: String,
}

/// Worker-local digest report emitted in `reportJson.cleanHandoff` after the surviving
/// supervisor terminates build descendants and verifies the on-disk journal was untouched.
///
/// Intentionally omits principal and lease identity fields so the control plane must bind
/// [`AuthenticatedHandoff`] from its own immutable lease ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkerHandoffReport {
    pub affinity_digest: String,
    pub handoff_digest: String,
    pub last_build_mtime_ns: u128,
}

/// Completion receipt returned by [`WorkerReconstructor::record_build_completed_verified`]
/// carrying the advanced monotonic timestamp, the worker-local report, and the full
/// handoff attestation bound to the trusted in-memory activation state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanHandoffReceipt {
    pub last_build_mtime_ns: u128,
    pub report: WorkerHandoffReport,
    pub handoff: AuthenticatedHandoff,
}
/// Why `/state/{target,build}` was invalidated before reconstruction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StateInvalidationReason {
    MissingOrCorruptStateManifest,
    InterruptedPreviousActivation,
    AffinityKeyChanged,
    SourceManifestChanged,
    BranchDiscontinuity,
    WriterDiscontinuity,
}

/// Summary receipt returned by [`WorkerReconstructor::reconstruct`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconstructionReceipt {
    pub manifest_digest: String,
    pub affinity_digest: String,
    pub applied_mtime_ns: u128,
    pub deleted_paths: Vec<String>,
    pub written_paths: Vec<String>,
    pub unchanged_paths: Vec<String>,
    pub invalidated_reasons: Vec<StateInvalidationReason>,
    /// Authoritative worker manifest state persisted at activation (`active = true`,
    /// `clean_handoff = false`). Callers retain this in memory so build completion
    /// verifies and writes handoff exclusively from trusted state and rederived affinity.
    pub state: WorkerManifestState,
}

/// Exclusive workspace + state directory layout inside a Cargo offload worker pod.
#[derive(Debug, Clone)]
pub struct WorkerPaths {
    /// `/workspace/<repo>`
    pub workspace_dir: PathBuf,
    /// `/state`
    pub state_dir: PathBuf,
}

impl WorkerPaths {
    /// Canonical in-pod layout `/workspace/<repo>` and `/state`.
    #[must_use]
    pub fn canonical(repo_name: &str) -> Self {
        Self {
            workspace_dir: PathBuf::from("/workspace").join(repo_name),
            state_dir: PathBuf::from("/state"),
        }
    }

    /// `/state/target`
    #[must_use]
    pub fn target_dir(&self) -> PathBuf {
        self.state_dir.join("target")
    }

    /// `/state/build`
    #[must_use]
    pub fn build_dir(&self) -> PathBuf {
        self.state_dir.join("build")
    }

    /// `/state/home`
    #[must_use]
    pub fn home_dir(&self) -> PathBuf {
        self.state_dir.join("home")
    }

    /// `/state/cache`
    #[must_use]
    pub fn cache_dir(&self) -> PathBuf {
        self.state_dir.join("cache")
    }

    /// `/state/cargo-projected`
    #[must_use]
    pub fn cargo_projected_dir(&self) -> PathBuf {
        self.state_dir.join("cargo-projected")
    }

    /// `/state/manifest.json`
    #[must_use]
    pub fn manifest_path(&self) -> PathBuf {
        self.state_dir.join("manifest.json")
    }

    /// `/state/.worker.lock`
    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.state_dir.join(".worker.lock")
    }
}

/// Container-side monotonic snapshot reconstructor operating under a fenced exclusive lease.
pub struct WorkerReconstructor {
    paths: WorkerPaths,
    journal_dir: PathBuf,
}

impl WorkerReconstructor {
    /// Create a reconstructor bound to `paths` with the journal under `paths.state_dir`.
    #[must_use]
    pub fn new(paths: WorkerPaths) -> Self {
        let journal_dir = paths.state_dir.clone();
        Self { paths, journal_dir }
    }

    /// Create a reconstructor whose journal (`manifest.json`, `.worker.lock`) lives in an
    /// isolated directory outside job-writable build state.
    #[must_use]
    pub fn with_journal_dir(paths: WorkerPaths, journal_dir: PathBuf) -> Self {
        Self { paths, journal_dir }
    }

    /// Path to the reconstructor's persisted journal manifest.
    #[must_use]
    pub fn manifest_path(&self) -> PathBuf {
        self.journal_dir.join("manifest.json")
    }

    /// Path to the reconstructor's exclusive lease lock file.
    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.journal_dir.join(".worker.lock")
    }

    fn invalidate_state_subdirs(&self) -> Result<()> {
        reset_state_subdir(&self.paths.target_dir())?;
        reset_state_subdir(&self.paths.build_dir())?;
        reset_state_subdir(&self.paths.home_dir())?;
        reset_state_subdir(&self.paths.cache_dir())?;
        reset_state_subdir(&self.paths.cargo_projected_dir())?;
        Ok(())
    }

    /// Acquire the exclusive lease lock and reconstruct `/workspace/<repo>` without an
    /// out-of-band [`AuthenticatedHandoff`] (failing closed by invalidating any prior
    /// sticky state on disk).
    pub fn reconstruct(
        &self,
        lease: &WorkerLease,
        affinity: &StickyVolumeKey,
        entries: &[SourceManifestEntry],
        blobs: &BTreeMap<String, Vec<u8>>,
        clock: &dyn WorkerClock,
    ) -> Result<ReconstructionReceipt> {
        self.reconstruct_with_handoff(lease, affinity, None, entries, blobs, clock)
    }

    /// Acquire the exclusive lease lock, validate fencing & authenticated sticky volume
    /// continuity against `previous_handoff`, reconstruct `/workspace/<repo>` without
    /// following symlinks, purge any stale/untracked files outside the new manifest before
    /// activation, preserve verified unchanged files, and stamp modified/new files with
    /// `max(worker_now, max(last_build_mtime, target_max_mtime) + 1ms)`.
    /// Any source manifest change wipes writable sticky state (`/state/{target,build,home,cache,cargo-projected}`).
    #[allow(
        clippy::too_many_lines,
        reason = "Worker reconstruction validates the manifest, acquires the exclusive lease, purges stale paths, and stamps mtimes atomically."
    )]
    pub fn reconstruct_with_handoff(
        &self,
        lease: &WorkerLease,
        affinity: &StickyVolumeKey,
        previous_handoff: Option<&AuthenticatedHandoff>,
        entries: &[SourceManifestEntry],
        blobs: &BTreeMap<String, Vec<u8>>,
        clock: &dyn WorkerClock,
    ) -> Result<ReconstructionReceipt> {
        //    hash/size BEFORE acquiring or mutating workspace files.
        let manifest_digest = compute_manifest_digest(entries)?;
        validate_worker_entries_and_blobs(entries, blobs)?;

        fs::create_dir_all(&self.paths.state_dir).with_context(|| {
            format!(
                "create worker state dir `{}`",
                self.paths.state_dir.display()
            )
        })?;
        fs::create_dir_all(&self.journal_dir).with_context(|| {
            format!("create worker journal dir `{}`", self.journal_dir.display())
        })?;
        fs::create_dir_all(&self.paths.workspace_dir).with_context(|| {
            format!(
                "create worker workspace dir `{}`",
                self.paths.workspace_dir.display()
            )
        })?;

        // 2. Acquire exclusive advisory OS file lock (zero unsafe; stabilized in Rust 1.89).
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())
            .context("open worker lease lock file")?;
        lock_file
            .lock()
            .context("acquire exclusive worker lease lock")?;

        // 3. Load prior journal manifest (if any) and enforce fencing generation.
        let prev_state = load_worker_state(&self.manifest_path());
        let affinity_digest = affinity.affinity_digest();
        let mut invalidated_reasons = Vec::new();

        if let Some(prev) = &prev_state {
            if lease.generation < prev.lease.generation {
                bail!(
                    "fenced out stale writer: generation {} < persisted generation {} (owner claim `{}`)",
                    lease.generation,
                    prev.lease.generation,
                    prev.lease.claim_id
                );
            }
            if lease.generation == prev.lease.generation && lease.claim_id != prev.lease.claim_id {
                bail!(
                    "fenced out conflicting writer at generation {}: claim `{}` != active `{}`",
                    lease.generation,
                    lease.claim_id,
                    prev.lease.claim_id
                );
            }
            if !prev.active {
                invalidated_reasons.push(StateInvalidationReason::InterruptedPreviousActivation);
            }
            if prev.affinity_digest != affinity_digest {
                invalidated_reasons.push(StateInvalidationReason::AffinityKeyChanged);
            }
            // Source manifest changes invalidate writable build state even on an otherwise
            // authenticated clean handoff: a prior build script could have replaced cached
            // dependency artifacts in `/state/target` (or files under `/state/{build,home,cache}`)
            // that a later benign revision would otherwise link into a signed artifact.
            if prev.manifest_digest != manifest_digest {
                invalidated_reasons.push(StateInvalidationReason::SourceManifestChanged);
            }
            if prev.lease.branch_id != lease.branch_id {
                invalidated_reasons.push(StateInvalidationReason::BranchDiscontinuity);
            }
            // Never trust a job-writable on-disk `active && cleanHandoff` bit across worker
            // restarts without an out-of-band `AuthenticatedHandoff` from the control plane
            // matching the immediately preceding lease (`generation + 1`), control-plane
            // principal/scope (`trust`, `owner`, `canonical_repo_id`, `worktree_id`,
            // `branch_id`), manifest digest, canonical handoff digest, and current rederived
            // affinity. Without that attestation (for example after a crash/SIGKILL, across
            // principals, or across a generation gap), always invalidate sticky state via
            // `WriterDiscontinuity`.
            let handoff_authenticated = prev.schema_version == WORKER_STATE_SCHEMA_VERSION
                && prev.active
                && prev.clean_handoff
                && previous_handoff.is_some_and(|attested| {
                    let computed = prev.canonical_handoff_digest();
                    !attested.owner.is_empty()
                        && !attested.trust.is_empty()
                        && !attested.canonical_repo_id.is_empty()
                        && !attested.worktree_id.is_empty()
                        && attested.claim_id != lease.claim_id
                        && attested.generation.checked_add(1) == Some(lease.generation)
                        && attested.claim_id == prev.lease.claim_id
                        && attested.generation == prev.lease.generation
                        && attested.pod_uid == prev.lease.pod_uid
                        && attested.branch_id == prev.lease.branch_id
                        && attested.branch_id == lease.branch_id
                        && attested.trust == affinity.trust
                        && attested.owner == affinity.owner
                        && attested.canonical_repo_id == affinity.canonical_repo_id
                        && attested.worktree_id == affinity.worktree_id
                        && attested.manifest_digest == prev.manifest_digest
                        && attested.affinity_digest == prev.affinity_digest
                        && attested.affinity_digest == affinity_digest
                        && attested.handoff_digest.len() == 64
                        && prev.handoff_digest.as_deref() == Some(attested.handoff_digest.as_str())
                        && constant_time_eq_bytes(
                            attested.handoff_digest.as_bytes(),
                            computed.as_bytes(),
                        )
                });
            if !handoff_authenticated {
                invalidated_reasons.push(StateInvalidationReason::WriterDiscontinuity);
            }
        } else if self.paths.target_dir().exists()
            || self.paths.build_dir().exists()
            || self.paths.home_dir().exists()
            || self.paths.cache_dir().exists()
            || self.paths.cargo_projected_dir().exists()
        {
            invalidated_reasons.push(StateInvalidationReason::MissingOrCorruptStateManifest);
        }

        // 4. Measure actual on-disk high-water mtime across `/state/{target,build}` BEFORE
        //    computing monotonic source mtime so even a mid-build clock rollback can NEVER
        //    leave changed inputs older than Cargo `.fingerprint` files!
        let disk_target_max_ns = if invalidated_reasons.is_empty() {
            max_mtime_in_dir(&self.paths.target_dir())
                .max(max_mtime_in_dir(&self.paths.build_dir()))
        } else {
            0
        };

        // 5. Invalidate `/state/{target,build,home,cache}` whenever continuity is broken
        //    so a sticky volume reassigned across owners/affinity keys can never carry
        //    attacker-controlled `.config/nix/nix.conf` or user cache files into the next
        //    `nix develop` invocation.
        if invalidated_reasons.is_empty() {
            fs::create_dir_all(self.paths.target_dir())?;
            fs::create_dir_all(self.paths.build_dir())?;
            fs::create_dir_all(self.paths.home_dir())?;
            fs::create_dir_all(self.paths.cache_dir())?;
        } else {
            self.invalidate_state_subdirs()?;
        }
        // 6. Compute monotonic timestamp for any modified/new files:
        //    `mtime >= max(worker_now, max(last_build_mtime, disk_target_max_mtime) + 1ms)`.
        // A new manifest invalidates writable caches, not the timestamp
        // authenticated by the previous lease's handoff.
        let prev_mtime_ns = if invalidated_reasons.is_empty()
            || invalidated_reasons == [StateInvalidationReason::SourceManifestChanged]
        {
            prev_state
                .as_ref()
                .map_or(0, |s| s.last_build_mtime_ns)
                .max(disk_target_max_ns)
        } else {
            0
        };
        let worker_now_ns = clock.now_unix_nanos();
        let next_mtime_ns =
            worker_now_ns.max(prev_mtime_ns.saturating_add(MONOTONIC_MTIME_STEP_NS));

        // 7. Mark state journal `active = false, clean_handoff = false` BEFORE touching `/workspace/<repo>`
        //    so any crash mid-reconstruction or mid-build invalidates `/state/{target,build}` next run.
        let mut tracked_files = if invalidated_reasons.is_empty() {
            prev_state
                .as_ref()
                .filter(|s| s.active)
                .map(|s| s.files.clone())
                .unwrap_or_default()
        } else {
            BTreeMap::new()
        };
        // A previous build can write the journal. Never use its keys as removal
        // paths until they have passed the same containment check as new entries.
        if tracked_files
            .keys()
            .any(|p| forbidden_path_reason(p, false).is_some())
        {
            bail!("unsafe path in persisted worker manifest");
        }
        let mut staging_state = WorkerManifestState {
            schema_version: WORKER_STATE_SCHEMA_VERSION,
            active: false,
            clean_handoff: false,
            lease: lease.clone(),
            affinity_digest: affinity_digest.clone(),
            manifest_digest: manifest_digest.clone(),
            last_build_mtime_ns: next_mtime_ns,
            files: tracked_files.clone(),
            handoff_digest: None,
        };
        write_worker_state_atomic(&self.manifest_path(), &staging_state)?;

        // 8. Phase 1: ALWAYS enumerate actual disk entries under `/workspace/<repo>` AND tracked
        //    entries so untracked/injected leftovers (e.g. stray `.cargo/config.toml`) and deleted
        //    or renamed paths are ALWAYS removed before activation (never following symlinks).
        let new_entry_map: BTreeMap<&str, &SourceManifestEntry> =
            entries.iter().map(|e| (e.path.as_str(), e)).collect();

        let mut paths_to_delete: BTreeSet<String> = BTreeSet::new();
        for old_path in tracked_files.keys() {
            match new_entry_map.get(old_path.as_str()) {
                None => {
                    paths_to_delete.insert(old_path.clone());
                }
                Some(new_e) => {
                    if tracked_files[old_path].kind != new_e.kind {
                        paths_to_delete.insert(old_path.clone());
                    }
                }
            }
        }
        for disk_rel in enumerate_existing_workspace_entries(&self.paths.workspace_dir)? {
            if !new_entry_map.contains_key(disk_rel.as_str()) {
                paths_to_delete.insert(disk_rel);
            }
        }

        let mut deleted_paths = Vec::new();
        for rel in &paths_to_delete {
            remove_workspace_entry_nofollow(&self.paths.workspace_dir, rel)?;
            tracked_files.remove(rel);
            deleted_paths.push(rel.clone());
        }

        // 9. Phase 2: Leave verified unchanged files untouched (verifying content SHA-256 + size +
        //    exec bit + mtime); write/update modified & new files with monotonic mtime.
        let mut written_paths = Vec::new();
        let mut unchanged_paths = Vec::new();
        let mut next_files = BTreeMap::new();

        for entry in entries {
            let is_unchanged = tracked_files.get(&entry.path).is_some_and(|prev| {
                prev.kind == entry.kind
                    && prev.executable == entry.executable
                    && prev.size == entry.size
                    && prev.sha256 == entry.sha256
                    && prev.link_target == entry.link_target
                    && verify_on_disk_unchanged(&self.paths.workspace_dir, &entry.path, prev)
            });

            if is_unchanged {
                let prev = tracked_files[&entry.path].clone();
                next_files.insert(entry.path.clone(), prev);
                unchanged_paths.push(entry.path.clone());
                continue;
            }

            ensure_real_parent_dirs_nofollow(&self.paths.workspace_dir, &entry.path)?;
            let dest = self.paths.workspace_dir.join(&entry.path);
            match entry.kind {
                SourceEntryKind::File => {
                    let sha = entry
                        .sha256
                        .as_deref()
                        .context("validated file entry missing sha256")?;
                    let bytes = blobs
                        .get(sha)
                        .with_context(|| format!("missing blob `{sha}` for `{}`", entry.path))?;
                    write_file_atomic_nofollow(&dest, bytes, entry.executable, next_mtime_ns)?;
                }
                SourceEntryKind::Symlink => {
                    let target = entry
                        .link_target
                        .as_deref()
                        .context("validated symlink entry missing linkTarget")?;
                    replace_symlink_nofollow(&dest, target)?;
                }
            }

            next_files.insert(
                entry.path.clone(),
                TrackedWorkerFile {
                    kind: entry.kind,
                    executable: entry.executable,
                    size: entry.size,
                    sha256: entry.sha256.clone(),
                    link_target: entry.link_target.clone(),
                    mtime_ns: next_mtime_ns,
                },
            );
            written_paths.push(entry.path.clone());
        }

        // 10. Atomically activate `/state/manifest.json` (`active = true`, `clean_handoff = false`
        //     until `record_build_completed` finishes).
        staging_state.active = true;
        staging_state.clean_handoff = false;
        staging_state.files = next_files;
        staging_state.last_build_mtime_ns = if written_paths.is_empty() && deleted_paths.is_empty()
        {
            prev_mtime_ns.max(worker_now_ns)
        } else {
            next_mtime_ns
        };
        write_worker_state_atomic(&self.manifest_path(), &staging_state)?;

        Ok(ReconstructionReceipt {
            manifest_digest,
            affinity_digest,
            applied_mtime_ns: staging_state.last_build_mtime_ns,
            deleted_paths,
            written_paths,
            unchanged_paths,
            invalidated_reasons,
            state: staging_state,
        })
    }

    /// Record clean build completion bound to trusted in-memory activation state and a
    /// freshly rederived sticky-volume affinity key.
    ///
    /// If untrusted build code modified, deleted, or symlinked the on-disk journal during
    /// execution (for example attempting to forge another owner's `affinityDigest`), all
    /// sticky subdirectories are wiped, the journal is forced unclean from trusted state,
    /// and an error is returned.
    pub fn record_build_completed_verified(
        &self,
        expected: &WorkerManifestState,
        affinity: &StickyVolumeKey,
        clock: &dyn WorkerClock,
    ) -> Result<CleanHandoffReceipt> {
        let trusted_affinity = affinity.affinity_digest();
        if !expected.active
            || expected.clean_handoff
            || expected.handoff_digest.is_some()
            || expected.affinity_digest != trusted_affinity
        {
            bail!("trusted worker activation state does not match rederived affinity");
        }
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())
            .context("open worker lease lock file")?;
        lock_file
            .lock()
            .context("acquire exclusive worker lease lock")?;

        let on_disk = load_worker_state(&self.manifest_path());
        if on_disk.as_ref() != Some(expected) {
            self.invalidate_state_subdirs()?;
            let mut invalidated = expected.clone();
            invalidated.active = false;
            invalidated.clean_handoff = false;
            invalidated.affinity_digest = trusted_affinity;
            invalidated.handoff_digest = None;
            write_worker_state_atomic(&self.manifest_path(), &invalidated)?;
            bail!("worker state journal tampered during build; invalidated sticky state");
        }

        let now_ns = clock.now_unix_nanos();
        let disk_max_ns = max_mtime_in_dir(&self.paths.target_dir())
            .max(max_mtime_in_dir(&self.paths.build_dir()));
        let mut handoff = expected.clone();
        handoff.active = true;
        handoff.clean_handoff = true;
        handoff.affinity_digest = trusted_affinity;
        handoff.last_build_mtime_ns = handoff.last_build_mtime_ns.max(now_ns).max(disk_max_ns);
        handoff.handoff_digest = None;
        let handoff_digest = handoff.canonical_handoff_digest();
        handoff.handoff_digest = Some(handoff_digest.clone());
        write_worker_state_atomic(&self.manifest_path(), &handoff)?;
        Ok(CleanHandoffReceipt {
            last_build_mtime_ns: handoff.last_build_mtime_ns,
            report: WorkerHandoffReport {
                affinity_digest: handoff.affinity_digest.clone(),
                handoff_digest: handoff_digest.clone(),
                last_build_mtime_ns: handoff.last_build_mtime_ns,
            },
            handoff: AuthenticatedHandoff {
                claim_id: handoff.lease.claim_id,
                generation: handoff.lease.generation,
                pod_uid: handoff.lease.pod_uid,
                trust: affinity.trust.clone(),
                owner: affinity.owner.clone(),
                canonical_repo_id: affinity.canonical_repo_id.clone(),
                worktree_id: affinity.worktree_id.clone(),
                branch_id: handoff.lease.branch_id,
                affinity_digest: handoff.affinity_digest,
                manifest_digest: handoff.manifest_digest,
                handoff_digest,
            },
        })
    }

    /// Wipe sticky subdirectories and persist an unclean journal bound to trusted
    /// activation state and freshly rederived affinity.
    pub fn invalidate_and_mark_unclean(
        &self,
        expected: &WorkerManifestState,
        affinity: &StickyVolumeKey,
    ) -> Result<()> {
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())
            .context("open worker lease lock file")?;
        lock_file
            .lock()
            .context("acquire exclusive worker lease lock")?;

        self.invalidate_state_subdirs()?;
        let mut invalidated = expected.clone();
        invalidated.active = false;
        invalidated.clean_handoff = false;
        invalidated.affinity_digest = affinity.affinity_digest();
        invalidated.handoff_digest = None;
        write_worker_state_atomic(&self.manifest_path(), &invalidated)?;
        Ok(())
    }

    /// Verify the journal was not forged during a failed or aborted build; if tampered,
    /// wipe sticky subdirectories and force an unclean journal bound to trusted affinity.
    pub fn verify_journal_or_invalidate_on_error(
        &self,
        expected: &WorkerManifestState,
        affinity: &StickyVolumeKey,
    ) -> Result<()> {
        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(self.lock_path())
            .context("open worker lease lock file")?;
        lock_file
            .lock()
            .context("acquire exclusive worker lease lock")?;

        if load_worker_state(&self.manifest_path()).as_ref() != Some(expected) {
            self.invalidate_state_subdirs()?;
            let mut invalidated = expected.clone();
            invalidated.active = false;
            invalidated.clean_handoff = false;
            invalidated.affinity_digest = affinity.affinity_digest();
            invalidated.handoff_digest = None;
            write_worker_state_atomic(&self.manifest_path(), &invalidated)?;
        }
        Ok(())
    }
}

/// Clean worker dev-shell environment configuration built per §4.2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerShellEnvironment {
    pub env: BTreeMap<String, String>,
    pub stripped_keys: Vec<String>,
    pub project_cargo_home_override: Option<String>,
}

/// Build the clean, credential-free worker dev-shell environment before entering the
/// locked dev shell and running Harbor's `cargo-home-hook.nix`.
///
/// - Sets `HOME=/state/home`, `XDG_CACHE_HOME=/state/cache`,
///   `CARGO_TARGET_DIR=/state/target`, `CARGO_BUILD_BUILD_DIR=/state/build`.
/// - Strips inherited host `CARGO_*`, `RUSTFLAGS`, `RUSTDOCFLAGS`, `RUSTC_WRAPPER`,
///   `SCCACHE_*`, and host credential/runtime variables.
/// - Verifies ZERO credential files exist inside `/state/home`, `/state/cache`, AND
///   any project-owned `CARGO_HOME` override BEFORE `cargo-home-hook.nix` runs.
/// - Detects project-owned `CARGO_HOME` overrides.
pub fn prepare_worker_dev_shell_env(
    paths: &WorkerPaths,
    inherited_env: &BTreeMap<String, String>,
    projected_worker_env: &BTreeMap<String, String>,
    project_config_cargo_home: Option<&str>,
    approved_worker_rustc_wrapper: Option<&str>,
) -> Result<WorkerShellEnvironment> {
    const SAFE_INHERIT: &[&str] = &[
        "PATH",
        "LANG",
        "LC_ALL",
        "TZ",
        "TERM",
        "SSL_CERT_FILE",
        "NIX_SSL_CERT_FILE",
    ];
    fs::create_dir_all(paths.home_dir())?;
    fs::create_dir_all(paths.cache_dir())?;
    fs::create_dir_all(paths.target_dir())?;
    fs::create_dir_all(paths.build_dir())?;

    // Verify ZERO credential files exist before `cargo-home-hook.nix` runs!
    check_worker_credentials(&paths.home_dir(), CargoHomes::Default)?;
    check_worker_credentials(&paths.cache_dir(), CargoHomes::Generated)?;

    let project_cargo_home_override = project_config_cargo_home
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    // Also inspect any project-owned CARGO_HOME override (since `cargo-home-hook.nix:35`
    // links `credentials.toml` / `credentials` from an active CARGO_HOME).
    if let Some(custom_home) = &project_cargo_home_override {
        let resolved = if Path::new(custom_home).is_absolute() {
            PathBuf::from(custom_home)
        } else {
            paths.workspace_dir.join(custom_home)
        };
        check_worker_credentials(&resolved, CargoHomes::Explicit)?;
    }

    let mut env = BTreeMap::new();
    let mut stripped_keys = Vec::new();

    for (k, v) in inherited_env {
        if SAFE_INHERIT.contains(&k.as_str()) {
            env.insert(k.clone(), v.clone());
        } else {
            stripped_keys.push(k.clone());
        }
    }
    stripped_keys.sort();

    // Canonical in-pod worker paths (NEVER exported to host parent shell).
    env.insert("HOME".to_string(), paths.home_dir().display().to_string());
    env.insert(
        "XDG_CACHE_HOME".to_string(),
        paths.cache_dir().display().to_string(),
    );
    // Prevent `nix develop` from loading user-writable `$HOME/.config/nix/nix.conf` plugins.
    env.insert("NIX_USER_CONF_FILES".to_string(), String::new());
    env.insert(
        "CARGO_TARGET_DIR".to_string(),
        paths.target_dir().display().to_string(),
    );
    env.insert(
        "CARGO_BUILD_BUILD_DIR".to_string(),
        paths.build_dir().display().to_string(),
    );
    // Apply projected worker parallelism env (`CARGO_BUILD_JOBS`, `NEXTEST_TEST_THREADS`,
    // `NUM_JOBS`, `CMAKE_BUILD_PARALLEL_LEVEL`), explicitly refusing any global `RUSTFLAGS`.
    for (k, v) in projected_worker_env {
        if k == "RUSTFLAGS" || k == "CARGO_HOME" || k.starts_with("SCCACHE_") {
            bail!("refusing disallowed projected worker environment key `{k}`");
        }
        env.insert(k.clone(), v.clone());
    }

    if let Some(wrapper) = approved_worker_rustc_wrapper {
        env.insert("RUSTC_WRAPPER".to_string(), wrapper.to_string());
        env.insert("CARGO_INCREMENTAL".to_string(), "0".to_string());
    }

    Ok(WorkerShellEnvironment {
        env,
        stripped_keys,
        project_cargo_home_override,
    })
}

/// Detect whether a project dev shell overrode `CARGO_HOME` away from Harbor's generated
/// `$XDG_CACHE_HOME/harbor-rs/cargo-config-*` home (per `cargo-home-hook.nix:14-56`).
#[must_use]
pub fn detect_project_cargo_home_override(
    post_shell_env: &BTreeMap<String, String>,
    paths: &WorkerPaths,
) -> Option<String> {
    let cargo_home = post_shell_env.get("CARGO_HOME")?.trim();
    if cargo_home.is_empty() {
        return None;
    }
    let expected_harbor_prefix = format!("{}/harbor-rs/cargo-config-", paths.cache_dir().display());
    let expected_default_home = format!("{}/.cargo", paths.home_dir().display());
    if cargo_home.starts_with(&expected_harbor_prefix) || cargo_home == expected_default_home {
        return None;
    }
    Some(cargo_home.to_string())
}

#[derive(Clone, Copy)]
enum CargoHomes {
    Default,
    Generated,
    Explicit,
    None,
}

/// Cargo may unpack public keys and credential-related source files into these
/// two trees. Never exempt the Cargo home itself or unrelated `registry` dirs.
fn is_dependency_source_tree(rel: &Path, homes: CargoHomes) -> bool {
    if !rel.ends_with("registry/src") && !rel.ends_with("git/checkouts") {
        return false;
    }
    let Some(home) = rel.parent().and_then(Path::parent) else {
        return false;
    };
    match homes {
        CargoHomes::None => false,
        CargoHomes::Explicit => home.as_os_str().is_empty(),
        CargoHomes::Default => home == Path::new(".cargo"),
        CargoHomes::Generated => {
            home.parent() == Some(Path::new("harbor-rs"))
                && home
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix("cargo-config-"))
                    .is_some_and(|hash| {
                        hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    })
        }
    }
}

/// Check worker state for credentials before Harbor's `cargo-home-hook.nix` executes.
pub fn verify_zero_credential_files(root: &Path) -> Result<()> {
    check_worker_credentials(root, CargoHomes::None)
}

fn check_worker_credentials(root: &Path, homes: CargoHomes) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    let entries = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            !entry.file_type().is_dir()
                || !entry
                    .path()
                    .strip_prefix(root)
                    .is_ok_and(|rel| is_dependency_source_tree(rel, homes))
        });
    for entry in entries {
        let entry = entry.with_context(|| format!("walk worker state dir `{}`", root.display()))?;
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let rel = entry
            .path()
            .strip_prefix(root)
            .unwrap_or(entry.path())
            .to_string_lossy()
            .to_ascii_lowercase();

        let is_cred = name == "credentials"
            || name == "credentials.toml"
            || name == ".netrc"
            || name == ".npmrc"
            || name == ".pypirc"
            || name == ".git-credentials"
            || name == "id_rsa"
            || name == "id_ed25519"
            || name == "id_ecdsa"
            || name == "id_dsa"
            || name.contains("credentials")
            || Path::new(&name).extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("age")
                    || ext.eq_ignore_ascii_case("pem")
                    || ext.eq_ignore_ascii_case("key")
                    || ext.eq_ignore_ascii_case("p12")
                    || ext.eq_ignore_ascii_case("pfx")
            })
            || rel.ends_with("attic/config.toml")
            || rel.ends_with(".kube/config")
            || rel.ends_with("kube/config")
            || rel.ends_with(".docker/config.json");

        if is_cred {
            bail!(
                "refusing worker execution: credential file `{}` found before cargo-home-hook",
                entry.path().display()
            );
        }
    }
    Ok(())
}

fn validate_worker_entries_and_blobs(
    entries: &[SourceManifestEntry],
    blobs: &BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    let mut seen_dirs: BTreeSet<String> = BTreeSet::new();
    let mut seen_entries: BTreeSet<&str> = BTreeSet::new();

    for entry in entries {
        if let Some(reason) = forbidden_path_reason(&entry.path, false) {
            bail!("worker refusing forbidden path `{}`: {reason}", entry.path);
        }
        seen_entries.insert(entry.path.as_str());

        let mut prefix = String::new();
        let parts: Vec<&str> = entry.path.split('/').collect();
        for seg in &parts[..parts.len().saturating_sub(1)] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            seen_dirs.insert(prefix.clone());
        }

        match entry.kind {
            SourceEntryKind::File => {
                let sha = entry
                    .sha256
                    .as_deref()
                    .with_context(|| format!("file `{}` missing sha256", entry.path))?;
                let bytes = blobs
                    .get(sha)
                    .with_context(|| format!("missing blob `{sha}` for `{}`", entry.path))?;
                if bytes.len() as u64 != entry.size {
                    bail!(
                        "blob size mismatch for `{}`: manifest={}, actual={}",
                        entry.path,
                        entry.size,
                        bytes.len()
                    );
                }
                let actual = sha256_hex(bytes);
                if actual != sha {
                    bail!(
                        "blob sha256 mismatch for `{}`: manifest={sha}, actual={actual}",
                        entry.path
                    );
                }
            }
            SourceEntryKind::Symlink => {
                let _target = entry
                    .link_target
                    .as_deref()
                    .with_context(|| format!("symlink `{}` missing linkTarget", entry.path))?;
            }
        }
    }

    for dir in &seen_dirs {
        if seen_entries.contains(dir.as_str()) {
            bail!(
                "manifest path collision: `{dir}` appears as both file/symlink and parent directory"
            );
        }
    }

    // Validate the complete symlink graph (catches chained dangling escapes like `jump -> .` + `link -> jump/../out`).
    validate_manifest_symlink_graph(entries)?;
    Ok(())
}

fn max_mtime_in_dir(dir: &Path) -> u128 {
    if !dir.exists() {
        return 0;
    }
    let mut max_ns = 0u128;
    for entry in WalkDir::new(dir).follow_links(false).into_iter().flatten() {
        if let Ok(meta) = entry.metadata() {
            let ft = FileTime::from_last_modification_time(&meta);
            if let Ok(secs) = u128::try_from(ft.unix_seconds()) {
                let ns = secs
                    .saturating_mul(1_000_000_000)
                    .saturating_add(u128::from(ft.nanoseconds()));
                max_ns = max_ns.max(ns);
            }
        }
    }
    max_ns
}

fn reset_state_subdir(dir: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || meta.is_file() {
            fs::remove_file(dir)
                .with_context(|| format!("remove non-dir state entry `{}`", dir.display()))?;
        } else {
            fs::remove_dir_all(dir)
                .with_context(|| format!("invalidate state dir `{}`", dir.display()))?;
        }
    }
    fs::create_dir_all(dir).with_context(|| format!("recreate state dir `{}`", dir.display()))?;
    Ok(())
}

fn load_worker_state(path: &Path) -> Option<WorkerManifestState> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let raw = fs::read_to_string(path).ok()?;
    let state = serde_json::from_str::<WorkerManifestState>(&raw).ok()?;
    if state.schema_version != WORKER_STATE_SCHEMA_VERSION {
        return None;
    }
    Some(state)
}

fn write_worker_state_atomic(path: &Path, state: &WorkerManifestState) -> Result<()> {
    let parent = path
        .parent()
        .context("worker manifest path has no parent directory")?;
    let tmp = parent.join(format!(".manifest.{}.tmp", uuid::Uuid::new_v4()));
    let json = serde_json::to_vec_pretty(state).context("serialize worker manifest state")?;
    {
        let mut f = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)
            .with_context(|| format!("create temp state manifest `{}`", tmp.display()))?;
        f.write_all(&json)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path).with_context(|| {
        format!(
            "atomically commit worker manifest `{}` -> `{}`",
            tmp.display(),
            path.display()
        )
    })?;
    Ok(())
}

fn ensure_real_parent_dirs_nofollow(workspace_root: &Path, rel: &str) -> Result<()> {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() <= 1 {
        return Ok(());
    }
    let mut cursor = workspace_root.to_path_buf();
    for seg in &parts[..parts.len() - 1] {
        cursor.push(seg);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    fs::remove_file(&cursor).with_context(|| {
                        format!("unlink symlink blocking directory `{}`", cursor.display())
                    })?;
                    fs::create_dir(&cursor)?;
                } else if !meta.file_type().is_dir() {
                    fs::remove_file(&cursor)?;
                    fs::create_dir(&cursor)?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cursor)
                    .with_context(|| format!("create directory `{}`", cursor.display()))?;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("stat dir `{}`", cursor.display()));
            }
        }
    }
    Ok(())
}

fn remove_workspace_entry_nofollow(workspace_root: &Path, rel: &str) -> Result<()> {
    let parts: Vec<&str> = rel.split('/').collect();
    let mut cursor = workspace_root.to_path_buf();
    for seg in &parts[..parts.len().saturating_sub(1)] {
        cursor.push(seg);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) | Err(_) => return Ok(()),
        }
    }
    if let Some(last) = parts.last() {
        cursor.push(last);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                    fs::remove_dir_all(&cursor)?;
                } else {
                    fs::remove_file(&cursor)?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let mut parent = cursor.parent();
    while let Some(dir) = parent {
        if dir == workspace_root || !dir.starts_with(workspace_root) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        parent = dir.parent();
    }
    Ok(())
}

fn verify_on_disk_unchanged(workspace_root: &Path, rel: &str, tracked: &TrackedWorkerFile) -> bool {
    let abs = workspace_root.join(rel);
    let Ok(meta) = fs::symlink_metadata(&abs) else {
        return false;
    };
    match tracked.kind {
        SourceEntryKind::File => {
            if !meta.file_type().is_file() || meta.len() != tracked.size {
                return false;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let disk_exec = meta.permissions().mode() & 0o111 != 0;
                if disk_exec != tracked.executable {
                    return false;
                }
            }
            let disk_ft = FileTime::from_last_modification_time(&meta);
            let expected_ft = nanos_to_filetime(tracked.mtime_ns);
            if disk_ft != expected_ft {
                return false;
            }
            // Verify actual on-disk content SHA-256 so equal-length tampered bytes
            // with restored mtime can NEVER bypass reconstruction!
            let Some(expected_sha) = tracked.sha256.as_deref() else {
                return false;
            };
            let Ok(disk_bytes) = fs::read(&abs) else {
                return false;
            };
            sha256_hex(&disk_bytes) == expected_sha
        }
        SourceEntryKind::Symlink => {
            if !meta.file_type().is_symlink() {
                return false;
            }
            fs::read_link(&abs)
                .ok()
                .and_then(|t| t.to_str().map(ToString::to_string))
                == tracked.link_target
        }
    }
}

fn write_file_atomic_nofollow(
    dest: &Path,
    bytes: &[u8],
    executable: bool,
    mtime_ns: u128,
) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dest)
        && meta.file_type().is_dir()
        && !meta.file_type().is_symlink()
    {
        fs::remove_dir_all(dest)?;
    }
    let parent = dest.parent().context("dest path missing parent")?;
    let tmp = parent.join(format!(".harbor-sync.{}.tmp", uuid::Uuid::new_v4()));
    {
        let mut f = File::create_new(&tmp)
            .with_context(|| format!("create staging file `{}`", tmp.display()))?;
        f.write_all(bytes)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = executable;

    let ft = nanos_to_filetime(mtime_ns);
    set_file_mtime(&tmp, ft)
        .with_context(|| format!("stamp monotonic mtime on `{}`", tmp.display()))?;
    fs::rename(&tmp, dest).with_context(|| {
        format!(
            "atomically replace `{}` with `{}`",
            dest.display(),
            tmp.display()
        )
    })?;
    Ok(())
}

fn replace_symlink_nofollow(dest: &Path, target: &str) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dest) {
        if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
            fs::remove_dir_all(dest)?;
        } else {
            fs::remove_file(dest)?;
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, dest)
            .with_context(|| format!("create symlink `{}` -> `{target}`", dest.display()))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (dest, target);
        bail!("symlinks are unsupported on this platform")
    }
}

fn enumerate_existing_workspace_entries(workspace_root: &Path) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for entry in WalkDir::new(workspace_root)
        .follow_links(false)
        .min_depth(1)
    {
        let entry = entry?;
        if entry.file_type().is_dir() && !entry.file_type().is_symlink() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(workspace_root)
            .unwrap_or(entry.path());
        let posix = rel
            .components()
            .map(|c| match c {
                Component::Normal(s) => s.to_str().context("non-UTF-8 workspace entry"),
                _ => bail!("invalid workspace entry"),
            })
            .collect::<Result<Vec<_>>>()?
            .join("/");
        if !posix.is_empty() {
            out.push(posix);
        }
    }
    Ok(out)
}

fn nanos_to_filetime(ns: u128) -> FileTime {
    let secs = i64::try_from(ns / 1_000_000_000).unwrap_or(i64::MAX);
    let subsec = u32::try_from(ns % 1_000_000_000).unwrap_or(0);
    FileTime::from_unix_time(secs, subsec)
}

fn constant_time_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(target_os = "linux")]
pub(super) use pod::run;

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub use pod::exec_artifact_build;

#[cfg(target_os = "linux")]
mod pod {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs::{self, File};
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail, ensure};
    use rustix::process::{
        DumpableBehavior, Pid, Signal, WaitOptions, getpid, kill_process, kill_process_group,
        set_child_subreaper, set_dumpable_behavior, wait, waitpid,
    };
    use serde::Deserialize;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    use super::{
        AuthenticatedHandoff, StickyVolumeKey, SystemWorkerClock, WorkerLease, WorkerManifestState,
        WorkerPaths, WorkerReconstructor, prepare_worker_dev_shell_env,
        verify_zero_credential_files, write_file_atomic_nofollow,
    };
    use crate::offload::artifacts::inspect_elf_bytes;
    use crate::offload::cargo_config::{
        CargoProjectionReport, HarborToolchainCapabilities, WorkerCapacity,
        default_native_linux_triple, project_cargo_configs, read_regular_file_bounded,
        shell_cargo_configs,
    };
    use crate::offload::cli::WorkerArgs;
    use crate::offload::nextest::{
        ListedNextestCase, TestId, parse_nextest_libtest_json_executed_with_inventory,
        parse_nextest_list_json,
    };
    use crate::offload::policy::{
        current_nix_system, evaluate_remote_eligibility, nextest_is_compile_only,
    };
    use crate::offload::snapshot::forbidden_path_reason;
    use crate::offload::wire::{
        ArtifactDescriptor, DEFAULT_MAX_BLOB_BYTES, DEFAULT_MAX_STREAM_BYTES, EventStreamKind,
        HEADER_GENERATION, OffloadOperation, RequestState, SourceManifestEntry,
        SourceManifestRequest, TerminalResult, compute_manifest_digest, hex_lower, sha256_hex,
    };

    // Kubernetes projects this immutable dispatch alongside the scoped token.
    // The source endpoint independently binds it to the staged claim and digest.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Dispatch {
        request_id: String,
        claim_id: String,
        generation: u64,
        repo_id: String,
        pod_uid: Option<String>,
        system: Option<String>,
        cpu_millis: Option<u32>,
        memory_mib: Option<u32>,
        manifest_digest: String,
        operation: OffloadOperation,
        argv: Vec<String>,
        cargo_projection: Option<Projection>,
        test_filter: Option<Value>,
        sandboxed: bool,
        owner: Option<String>,
        pool_id: Option<String>,
        branch_id: Option<String>,
        worktree_id: Option<String>,
        #[serde(default)]
        required_cpu_features: Vec<String>,
        #[serde(default)]
        outputs: Vec<String>,
        #[serde(default)]
        previous_handoff: Option<AuthenticatedHandoff>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Projection {
        working_dir_rel: String,
        original_digest: String,
        projected_digest: String,
        worker_jobs: u32,
        worker_env: BTreeMap<String, String>,
        projected_files: Vec<ProjectedFile>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ProjectedFile {
        rel_path: String,
        original_digest: String,
        projected_digest: String,
        content: String,
    }

    struct ResolvedWorkerArgs {
        gateway_url: String,
        tls_ca_cert: PathBuf,
        request_id: String,
        generation: u64,
        pod_uid: String,
        token_file: PathBuf,
    }

    #[derive(Clone)]
    struct RunningJob {
        pid: Pid,
        cgroup: Option<PathBuf>,
    }

    struct GatewayChildGuard<'a> {
        children: &'a Mutex<BTreeSet<u32>>,
        pid: u32,
    }

    impl Drop for GatewayChildGuard<'_> {
        fn drop(&mut self) {
            self.children
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.pid);
        }
    }

    struct Gateway<'a> {
        args: &'a ResolvedWorkerArgs,
        revoked: Arc<AtomicBool>,
        running: Mutex<Option<RunningJob>>,
        transport_children: Mutex<BTreeSet<u32>>,
    }

    impl Gateway<'_> {
        fn active(&self) -> Result<()> {
            ensure!(
                !self.revoked.load(Ordering::Acquire),
                "worker lease revoked"
            );
            Ok(())
        }

        fn revoke(&self) {
            self.revoked.store(true, Ordering::Release);
            let active_job = self
                .running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if let Some(job) = active_job {
                if let Some(cg) = job.cgroup.as_deref() {
                    let _ = fs::write(cg.join("cgroup.kill"), b"1");
                }
                let _ = kill_process_group(job.pid, Signal::KILL);
                kill_live_descendants_once(job.cgroup.as_deref(), Some(&self.transport_children));
            }
        }
        // curl >= 8.3 reads the projected token itself. No bearer bytes in argv,
        // environment, stderr, or Cargo's pipes. Never follow redirects or use
        // inherited proxy settings, user curlrc, or alternative trust anchors.
        fn request(&self, method: &str, route: &str, body: &[u8], limit: u64) -> Result<Vec<u8>> {
            self.active()?;
            let a = self.args;
            let url = format!(
                "{}/v1/internal/requests/{}/{route}",
                a.gateway_url.trim_end_matches('/'),
                a.request_id
            );
            let curl_bin = which::which("curl").unwrap_or_else(|_| PathBuf::from("curl"));
            let mut cmd = Command::new(&curl_bin);
            cmd.env_clear()
                .args([
                    "--disable",
                    "--silent",
                    "--globoff",
                    "--proto",
                    "=https",
                    "--connect-timeout",
                    "5",
                    "--max-time",
                    if method == "PUT" { "300" } else { "12" },
                    "--cacert",
                ])
                .arg(&a.tls_ca_cert)
                .arg("--variable")
                .arg(format!("token@{}", a.token_file.display()))
                .args(["--expand-header", "Authorization: Bearer {{token:trim}}"])
                .arg("--header")
                .arg(format!("{HEADER_GENERATION}: {}", a.generation))
                .arg("--header")
                .arg(format!("X-Canix-Pod-Uid: {}", a.pod_uid))
                .arg("--max-filesize")
                .arg(limit.to_string())
                .args([
                    "--write-out",
                    "\n%{http_code}:%header{content-encoding}:%{content_type}",
                    "--request",
                    method,
                    "--url",
                    &url,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped());
            if method == "PUT" {
                // Stream stdin instead of making curl buffer a second ELF copy.
                cmd.args([
                    "--header",
                    "Content-Type: application/octet-stream",
                    "--header",
                    "Transfer-Encoding:",
                    "--header",
                    "Expect:",
                    "--header",
                ])
                .arg(format!("Content-Length: {}", body.len()))
                .args(["--upload-file", "-"])
                .stdin(Stdio::piped());
            } else if method == "POST" {
                cmd.args([
                    "--header",
                    "Content-Type: application/json",
                    "--data-binary",
                    "@-",
                ])
                .stdin(Stdio::piped());
            }
            let mut child = {
                let mut active = self
                    .transport_children
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let child = cmd
                    .spawn()
                    .context("start worker HTTPS transport (curl >= 8.3)")?;
                active.insert(child.id());
                child
            };
            let child_guard = GatewayChildGuard {
                children: &self.transport_children,
                pid: child.id(),
            };
            let write = child.stdin.take().map(|mut input| input.write_all(body));
            let out = child.wait_with_output()?;
            drop(child_guard);
            let mut bytes = out.stdout;
            let end = bytes
                .iter()
                .rposition(|b| *b == b'\n')
                .context("missing gateway HTTP status")?;
            let trailer = std::str::from_utf8(&bytes[end + 1..])?;
            let (code, encoding) = trailer.split_once(':').context("invalid HTTP status")?;
            if matches!(code, "401" | "403" | "409" | "410" | "412") {
                self.revoke();
            }
            ensure!(
                out.status.success() && code.starts_with('2'),
                "gateway {method} {route}: HTTP {code}, curl {}",
                out.status
            );
            write.transpose()?;
            self.active()?;
            let zstd = encoding.starts_with("zstd:") || encoding.starts_with(":application/zstd");
            bytes.truncate(end);
            if zstd {
                let mut payload = Vec::new();
                let mut decoder = zstd::Decoder::new(bytes.as_slice())?;
                decoder.window_log_max(26)?;
                decoder.take(limit + 1).read_to_end(&mut payload)?;
                ensure!(
                    payload.len() as u64 <= limit,
                    "oversized compressed gateway response"
                );
                return Ok(payload);
            }
            Ok(bytes)
        }

        fn post(&self, route: &str, value: &impl serde::Serialize) -> Result<Vec<u8>> {
            self.request("POST", route, &serde_json::to_vec(value)?, 64 * 1024)
        }

        fn heartbeat(&self) -> Result<()> {
            let response = self.post(
                "heartbeat",
                &json!({
                    "generation": self.args.generation, "podUid": self.args.pod_uid,
                }),
            )?;
            if !response.is_empty() {
                let ack: Value = serde_json::from_slice(&response)?;
                ensure!(
                    ack["revoked"] != true
                        && ack["renewed"] != false
                        && ack
                            .get("generation")
                            .is_none_or(|g| g == self.args.generation)
                        && ack.get("podUid").is_none_or(|p| p == &self.args.pod_uid)
                        && ack.get("state").is_none_or(|s| s == "running"),
                    "gateway fenced worker heartbeat"
                );
            }
            Ok(())
        }

        fn event(&self, stream: EventStreamKind, payload: &Value) -> Result<()> {
            self.post("events", &json!({"stream":stream, "payload":payload}))?;
            Ok(())
        }
    }

    fn directory(path: &Path) -> Result<()> {
        fs::create_dir_all(path)?;
        ensure!(
            path.is_absolute() && path.canonicalize()? == path,
            "worker directory must be absolute and symlink-free: {}",
            path.display()
        );
        Ok(())
    }

    fn safe_id(s: &str) -> bool {
        !matches!(s, "" | "." | "..")
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    }

    fn open_regular(path: &Path) -> Result<File> {
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
        // Never follow a symlink installed by a previous build, even if a
        // background child swaps the path between inspection and open.
        let file = File::from(openat2(
            CWD,
            path,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )?);
        ensure!(
            file.metadata()?.is_file(),
            "not a regular file: {}",
            path.display()
        );
        Ok(file)
    }

    fn cached_blob(root: &Path, entry: &SourceManifestEntry, digest: &str) -> Option<Vec<u8>> {
        let path = root.join(&entry.path);
        let file = open_regular(&path).ok()?;
        if file.metadata().ok()?.len() != entry.size {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(entry.size + 1).read_to_end(&mut bytes).ok()?;
        (sha256_hex(&bytes) == digest).then_some(bytes)
    }

    fn sources(
        gateway: &Gateway<'_>,
        job: &Dispatch,
        paths: &WorkerPaths,
        journal_dir: &Path,
    ) -> Result<SourceManifestRequest> {
        let response = gateway.request("GET", "source/manifest", &[], DEFAULT_MAX_BLOB_BYTES)?;
        let source: SourceManifestRequest = serde_json::from_slice(&response)?;
        ensure!(
            source.generation == job.generation
                && source.claim_id == job.claim_id
                && source.manifest_digest == job.manifest_digest
                && compute_manifest_digest(&source.entries)? == job.manifest_digest,
            "staged manifest does not match worker dispatch"
        );
        for name in ["flake.nix", "flake.lock"] {
            ensure!(
                source
                    .entries
                    .iter()
                    .any(|e| e.path == name && e.sha256.is_some()),
                "locked dev shell requires a staged {name}"
            );
        }
        for name in ["target", "build", "home", "cache", "cargo-projected"] {
            let path = paths.state_dir.join(name);
            if let Ok(meta) = path.symlink_metadata() {
                ensure!(meta.is_dir(), "unsafe worker state entry: {name}");
            }
        }
        for name in [".worker.lock", "manifest.json"] {
            let path = journal_dir.join(name);
            if let Ok(meta) = path.symlink_metadata() {
                ensure!(meta.is_file(), "unsafe worker journal entry: {name}");
            }
        }
        Ok(source)
    }

    struct TrustedHandoff {
        state: WorkerManifestState,
        affinity: StickyVolumeKey,
    }

    fn reconstruct(
        gateway: &Gateway<'_>,
        job: &Dispatch,
        paths: &WorkerPaths,
        journal_dir: &Path,
        source: &SourceManifestRequest,
        key: &StickyVolumeKey,
    ) -> Result<(u128, WorkerManifestState)> {
        let mut blobs = BTreeMap::new();
        let mut remaining = DEFAULT_MAX_STREAM_BYTES;
        for entry in &source.entries {
            gateway.active()?;
            ensure!(
                forbidden_path_reason(&entry.path, false).is_none(),
                "forbidden staged path"
            );
            let Some(digest) = &entry.sha256 else {
                continue;
            };
            ensure!(
                entry.size <= DEFAULT_MAX_BLOB_BYTES && entry.size <= remaining,
                "source size limit exceeded"
            );
            remaining -= entry.size;
            if !blobs.contains_key(digest) {
                let bytes = match cached_blob(&paths.workspace_dir, entry, digest) {
                    Some(bytes) => bytes,
                    None => gateway.request(
                        "GET",
                        &format!("source/blobs/{digest}"),
                        &[],
                        DEFAULT_MAX_BLOB_BYTES,
                    )?,
                };
                ensure!(
                    bytes.len() as u64 == entry.size,
                    "source blob size mismatch"
                );
                blobs.insert(digest.clone(), bytes);
            }
        }
        gateway.active()?;
        let lease = WorkerLease {
            claim_id: job.claim_id.clone(),
            generation: job.generation,
            pod_uid: gateway.args.pod_uid.clone(),
            branch_id: job.branch_id.clone(),
        };
        // Never reuse sticky state when the control plane did not authenticate an explicit
        // owner principal on this dispatch.
        let previous_handoff = if job.owner.as_deref().is_some_and(|o| !o.is_empty()) {
            job.previous_handoff.as_ref()
        } else {
            None
        };
        let receipt =
            WorkerReconstructor::with_journal_dir(paths.clone(), journal_dir.to_path_buf())
                .reconstruct_with_handoff(
                    &lease,
                    key,
                    previous_handoff,
                    &source.entries,
                    &blobs,
                    &SystemWorkerClock,
                )?;
        Ok((receipt.applied_mtime_ns, receipt.state))
    }

    fn affinity(job: &Dispatch, source: &SourceManifestRequest) -> StickyVolumeKey {
        let locks: BTreeMap<_, _> = source
            .entries
            .iter()
            .filter_map(|entry| {
                let name = entry.path.rsplit('/').next()?;
                (Path::new(name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lock"))
                    || matches!(name, "flake.nix" | "rust-toolchain" | "rust-toolchain.toml"))
                .then(|| (entry.path.clone(), entry.sha256.clone().unwrap_or_default()))
            })
            .collect();
        let shell = sha256_hex(
            json!([locks.get("flake.nix"), locks.get("flake.lock")])
                .to_string()
                .as_bytes(),
        );
        let mut args = job.argv.iter().take_while(|a| a.as_str() != "--");
        let mut target = default_native_linux_triple();
        let mut profile = "dev".to_owned();
        let mut features = Vec::new();
        while let Some(arg) = args.next() {
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
            let mut value = || {
                inline
                    .or_else(|| args.next().map(String::as_str))
                    .unwrap_or_default()
            };
            match flag {
                "--target" => value().clone_into(&mut target),
                "--profile" => value().clone_into(&mut profile),
                "-r" | "--release" => "release".clone_into(&mut profile),
                "-F" | "--features" => {
                    features.extend(value().split([',', ' ']).map(str::to_owned));
                }
                "--all-features" | "--no-default-features" => features.push(arg.clone()),
                _ if flag.starts_with("-F") => features.push(arg.clone()),
                _ => {}
            }
        }
        StickyVolumeKey {
            trust: format!(
                "{}:{}",
                job.pool_id.as_deref().unwrap_or_default(),
                job.sandboxed
            ),
            // Never share a warm slot across unknown principals.
            owner: job.owner.clone().unwrap_or_else(|| job.claim_id.clone()),
            canonical_repo_id: job.repo_id.clone(),
            worktree_id: job
                .worktree_id
                .clone()
                .unwrap_or_else(|| job.repo_id.clone()),
            system: current_nix_system(),
            target_triple: target,
            toolchain_dev_shell_digest: shell,
            lock_digests: locks,
            projected_config_digest: job
                .cargo_projection
                .as_ref()
                .map(|p| p.projected_digest.clone())
                .unwrap_or_default(),
            profile,
            features,
        }
    }

    struct Shell {
        cwd: PathBuf,
        env: BTreeMap<String, String>,
        argv: Vec<String>,
    }

    fn verified_projection(
        root: &Path,
        cwd: &Path,
        job: &Dispatch,
    ) -> Result<CargoProjectionReport> {
        let p = job.cargo_projection.as_ref();
        let mut capacity = WorkerCapacity {
            explicit_cli_jobs: p.map(|p| p.worker_jobs),
            ..WorkerCapacity::default()
        };
        if let Some(cpu) = job.cpu_millis {
            capacity.cpu_millis = cpu;
        }
        if let Some(memory) = job.memory_mib {
            capacity.usable_mib = memory;
        }
        let mut report = project_cargo_configs(
            root,
            cwd,
            &capacity,
            &HarborToolchainCapabilities::default(),
        )?;
        let Some(p) = p else {
            ensure!(report.files.is_empty(), "missing Cargo config projection");
            return Ok(report);
        };
        // A digest supplied alongside arbitrary replacement TOML is not authorization.
        // Reproduce the two legal client projections, then use only locally derived bytes.
        if report.projected_digest != p.projected_digest {
            let caps = HarborToolchainCapabilities {
                supplies_verified_clang_mold: true,
                generated_mold_flags: vec!["-Clink-arg=-fuse-ld=mold".into()],
                ..HarborToolchainCapabilities::default()
            };
            report = project_cargo_configs(root, cwd, &capacity, &caps)?;
        }
        ensure!(
            report.original_digest == p.original_digest
                && report.projected_digest == p.projected_digest
                && report.files.len() == p.projected_files.len()
                && report
                    .files
                    .iter()
                    .zip(&p.projected_files)
                    .all(|(local, remote)| local.rel_path == remote.rel_path
                        && local.original_digest == remote.original_digest
                        && local.projected_digest == remote.projected_digest
                        && local.projected_content == remote.content),
            "projection does not match staged Cargo config hierarchy"
        );
        ensure!(
            p.worker_jobs > 0
                && p.worker_env.len() == report.worker_env.len()
                && p.worker_env
                    .iter()
                    .all(|(k, v)| report.worker_env.contains_key(k)
                        && v.parse::<u32>() == Ok(p.worker_jobs)),
            "invalid worker environment projection"
        );
        Ok(report)
    }

    fn resolve_wire_manifest_paths(root: &Path, argv: &[String]) -> Result<Vec<String>> {
        let mut resolved = Vec::with_capacity(argv.len());
        let mut idx = 0usize;
        while idx < argv.len() {
            let arg = &argv[idx];
            if arg == "--" {
                resolved.extend_from_slice(&argv[idx..]);
                break;
            }
            let manifest_val = if arg == "--manifest-path" || arg == "-m" {
                let val = argv.get(idx + 1).context("missing manifest path")?;
                idx += 2;
                Some(val.as_str())
            } else if let Some(val) = arg
                .strip_prefix("--manifest-path=")
                .or_else(|| arg.strip_prefix("-m="))
            {
                idx += 1;
                Some(val)
            } else if let Some(val) = arg.strip_prefix("-m")
                && !val.is_empty()
            {
                idx += 1;
                Some(val)
            } else {
                None
            };
            if let Some(val) = manifest_val {
                ensure!(
                    forbidden_path_reason(val, false).is_none(),
                    "invalid manifest path"
                );
                resolved.push("--manifest-path".to_owned());
                resolved.push(root.join(val).display().to_string());
                continue;
            }
            resolved.push(arg.clone());
            idx += 1;
        }
        Ok(resolved)
    }

    /// Recreate validated missing working directories (e.g. an empty repository subdirectory
    /// omitted from the source snapshot) without ever following or deleting snapshot entries.
    fn ensure_working_directory_nofollow(root: &Path, rel: &str) -> Result<PathBuf> {
        let mut cwd = root.to_path_buf();
        if rel != "." {
            for segment in rel.split('/') {
                ensure!(
                    !matches!(segment, "" | "." | ".."),
                    "invalid working directory component"
                );
                cwd.push(segment);
                match fs::symlink_metadata(&cwd) {
                    Ok(meta) => ensure!(
                        meta.file_type().is_dir() && !meta.file_type().is_symlink(),
                        "working directory component `{}` is not a real directory",
                        cwd.display()
                    ),
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {
                        fs::create_dir(&cwd).with_context(|| {
                            format!("create working directory `{}`", cwd.display())
                        })?;
                    }
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!("stat working directory `{}`", cwd.display())
                        });
                    }
                }
            }
        }
        let canonical = cwd
            .canonicalize()
            .with_context(|| format!("canonicalize working directory `{}`", cwd.display()))?;
        ensure!(
            canonical == cwd && canonical.starts_with(root) && canonical.is_dir(),
            "working directory escapes workspace"
        );
        Ok(canonical)
    }

    fn prepare(paths: &WorkerPaths, job: &Dispatch, stamp: u128) -> Result<Shell> {
        let root = &paths.workspace_dir;
        let projection = job.cargo_projection.as_ref();
        let rel = projection.map_or(".", |p| p.working_dir_rel.as_str());
        ensure!(
            rel == "." || forbidden_path_reason(rel, false).is_none(),
            "invalid working directory"
        );
        let cwd = ensure_working_directory_nofollow(root, rel)?;
        let report = verified_projection(root, &cwd, job)?;
        let wire_argv = resolve_wire_manifest_paths(root, &job.argv)?;
        let subcommand = job.operation.as_str().trim_start_matches("cargo-");
        let authorized = evaluate_remote_eligibility(
            root,
            &cwd,
            subcommand,
            &wire_argv,
            &BTreeMap::new(),
            &report,
        )?;
        let mut argv = authorized.remote_argv;
        let mut options = argv.iter_mut();
        while let Some(arg) = options.next() {
            if arg == "--" {
                break;
            }
            if arg == "--manifest-path" {
                let path = options.next().context("missing manifest path")?;
                ensure!(
                    forbidden_path_reason(path, false).is_none(),
                    "invalid manifest path"
                );
                *path = root.join(&*path).display().to_string();
            }
        }
        let projected = paths.state_dir.join("cargo-projected");
        directory(&projected)?;
        verify_zero_credential_files(&projected)?;
        argv = crate::offload::policy::clamp_remote_argv_parallelism(
            &argv,
            job.operation,
            report.worker_jobs,
        );
        // Preserve Cargo's config discovery, includes and relative paths.
        // Passing a second --config would append array flags twice.
        for file in &report.files {
            if file.changed {
                let dest = root.join(&file.rel_path);
                let canonical_dest = dest.canonicalize()?;
                ensure!(
                    canonical_dest.starts_with(root) && canonical_dest.is_file(),
                    "Cargo projection target escapes workspace"
                );
                let parent = dest
                    .parent()
                    .context("Cargo projection path missing parent")?;
                let canonical_parent = parent.canonicalize()?;
                ensure!(
                    canonical_parent.starts_with(root) && canonical_parent.is_dir(),
                    "Cargo projection parent escapes workspace"
                );
                let install_target = canonical_parent.join(
                    dest.file_name()
                        .context("Cargo projection path missing filename")?,
                );
                write_file_atomic_nofollow(
                    &install_target,
                    file.projected_content.as_bytes(),
                    false,
                    stamp,
                )?;
            }
        }
        let config = report
            .files
            .first()
            .map_or("", |f| f.projected_content.as_str());
        write_file_atomic_nofollow(
            &projected.join("config.toml"),
            config.as_bytes(),
            false,
            stamp,
        )?;
        let shell = prepare_worker_dev_shell_env(
            paths,
            &std::env::vars().collect(),
            &report.worker_env,
            report.project_cargo_home_override.as_deref(),
            None,
        )?;
        Ok(Shell {
            cwd,
            env: shell.env,
            argv,
        })
    }

    // The artifact architecture is known only after inspecting the ELF. A null
    // entry means this architecture has an unmapped CPU requirement, not none.
    type ShellCpu = BTreeMap<String, Option<Vec<String>>>;
    const CPU_REPORT: &str = "\x1eharbor-worker-cpu-v1:";

    #[derive(Default)]
    struct Output {
        executables: BTreeSet<PathBuf>,
        expect_cpu_report: bool,
        shell_cpu: Option<ShellCpu>,
        shared_libs: BTreeSet<String>,
        executed: BTreeSet<TestId>,
        inventory: String,
        listed: Vec<ListedNextestCase>,
        consume_internal_cargo_json: bool,
        quiet_cargo_run: bool,
    }

    impl Output {
        fn line(
            &mut self,
            gateway: &Gateway<'_>,
            stream: EventStreamKind,
            line: String,
            listing: bool,
        ) -> Result<()> {
            if stream == EventStreamKind::Stdout {
                if listing {
                    ensure!(
                        self.inventory.len() + line.len() < 32 * 1024 * 1024,
                        "nextest inventory too large"
                    );
                    self.inventory.push_str(&line);
                    self.inventory.push('\n');
                    return Ok(());
                }
                if self.expect_cpu_report
                    && let Some((prefix, report)) = line.split_once(CPU_REPORT)
                {
                    ensure!(self.shell_cpu.is_none(), "duplicate worker CPU report");
                    self.shell_cpu =
                        Some(serde_json::from_str(report).context("invalid worker CPU report")?);
                    if !prefix.is_empty() {
                        gateway.event(stream, &Value::String(prefix.to_owned()))?;
                    }
                    return Ok(());
                }
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    let reason = value["reason"].as_str();
                    if reason == Some("compiler-message") {
                        if self.consume_internal_cargo_json {
                            let level = value["message"]["level"].as_str();
                            if self.quiet_cargo_run && level != Some("error") {
                                return Ok(());
                            }
                            if let Some(rendered) = value["message"]["rendered"].as_str() {
                                let trimmed = rendered.trim_end_matches('\n');
                                if !trimmed.is_empty() {
                                    gateway.event(
                                        EventStreamKind::Stderr,
                                        &Value::String(trimmed.to_owned()),
                                    )?;
                                }
                            }
                            return Ok(());
                        }
                        return gateway.event(EventStreamKind::Diagnostic, &value);
                    }
                    if reason == Some("compiler-artifact") {
                        if let Some(filenames) = value["filenames"].as_array() {
                            for filename in filenames.iter().filter_map(Value::as_str) {
                                let file_path = Path::new(filename);
                                if let Some(name) = file_path.file_name().and_then(|n| n.to_str())
                                    && (file_path
                                        .extension()
                                        .is_some_and(|ext| ext.eq_ignore_ascii_case("so"))
                                        || name.contains(".so."))
                                {
                                    self.shared_libs.insert(name.to_owned());
                                }
                            }
                        }
                        if let Some(path) = value["executable"].as_str()
                            && value["target"]["kind"].as_array().is_some_and(|kinds| {
                                kinds.iter().any(|k| k == "bin" || k == "example")
                            })
                            && value["profile"]["test"] != true
                        {
                            self.executables.insert(PathBuf::from(path));
                        }
                        if self.consume_internal_cargo_json {
                            return Ok(());
                        }
                    }
                    if self.consume_internal_cargo_json
                        && matches!(reason, Some("build-finished" | "build-script-executed"))
                    {
                        return Ok(());
                    }
                    if value["type"] == "test" {
                        self.executed
                            .extend(parse_nextest_libtest_json_executed_with_inventory(
                                &line,
                                &self.listed,
                            ));
                    }
                }
            }
            gateway.event(stream, &Value::String(line))
        }
    }

    // Both pipes must drain concurrently, but a single sender determines gateway
    // event ordering. Bounded lines and backpressure avoid buffering a whole build.
    fn pump(
        input: impl Read,
        stream: EventStreamKind,
        tx: &mpsc::SyncSender<Result<(EventStreamKind, String)>>,
    ) {
        let mut reader = BufReader::new(input);
        loop {
            let mut line = Vec::new();
            match reader
                .by_ref()
                .take(8 * 1024 * 1024)
                .read_until(b'\n', &mut line)
            {
                Ok(0) => break,
                Err(e) => {
                    let _ = tx.send(Err(e.into()));
                    break;
                }
                Ok(_) => {}
            }
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            let line = String::from_utf8(line)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
            if tx.send(Ok((stream, line))).is_err() {
                break;
            }
        }
    }

    static JOB_CGROUP_SEQ: AtomicU64 = AtomicU64::new(1);

    #[derive(Debug, Clone, Copy)]
    struct ProcEntry {
        ppid: u32,
        pgrp: u32,
        state: char,
    }

    fn parse_proc_stat(content: &str) -> Option<ProcEntry> {
        let after_comm = content.rsplit_once(") ")?.1;
        let mut fields = after_comm.split_ascii_whitespace();
        let state = fields.next()?.chars().next()?;
        let ppid = fields.next()?.parse::<u32>().ok()?;
        let pgrp = fields.next()?.parse::<u32>().ok()?;
        Some(ProcEntry { ppid, pgrp, state })
    }

    fn scan_proc_entries() -> Result<BTreeMap<u32, ProcEntry>> {
        let mut entries = BTreeMap::new();
        for item in fs::read_dir("/proc").context("read /proc for descendant verification")? {
            let Ok(entry) = item else {
                continue;
            };
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            if let Some(parsed) = parse_proc_stat(&stat) {
                entries.insert(pid, parsed);
            }
        }
        Ok(entries)
    }

    fn read_cgroup_pids(cg_dir: &Path) -> BTreeSet<u32> {
        let Ok(raw) = fs::read_to_string(cg_dir.join("cgroup.procs")) else {
            return BTreeSet::new();
        };
        raw.lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect()
    }

    fn detect_writable_cgroup_parent() -> Option<PathBuf> {
        if let Some(raw) = std::env::var_os("CANIX_WORKER_CGROUP_DIR")
            && !raw.is_empty()
        {
            let dir = PathBuf::from(raw);
            if dir.join("cgroup.procs").exists() {
                return Some(dir);
            }
        }
        let raw = fs::read_to_string("/proc/self/cgroup").ok()?;
        for line in raw.lines() {
            if let Some(rel) = line.strip_prefix("0::") {
                let trimmed = rel.trim().trim_start_matches('/');
                let dir = if trimmed.is_empty() {
                    PathBuf::from("/sys/fs/cgroup")
                } else {
                    PathBuf::from("/sys/fs/cgroup").join(trimmed)
                };
                if dir.join("cgroup.procs").exists() {
                    return Some(dir);
                }
            }
        }
        None
    }

    fn create_job_cgroup(child_pid: u32) -> Option<PathBuf> {
        let parent = detect_writable_cgroup_parent()?;
        let seq = JOB_CGROUP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!("harbor-job-{}-{seq}", std::process::id()));
        fs::create_dir(&candidate).ok()?;
        if !candidate.join("cgroup.procs").exists() {
            let _ = fs::remove_dir(&candidate);
            return None;
        }
        if fs::write(candidate.join("cgroup.procs"), format!("{child_pid}\n")).is_err() {
            let _ = fs::remove_dir(&candidate);
            return None;
        }
        Some(candidate)
    }

    fn pid_from_u32(raw: u32) -> Option<Pid> {
        i32::try_from(raw).ok().and_then(Pid::from_raw)
    }

    fn collect_descendants_and_excluded(
        entries: &BTreeMap<u32, ProcEntry>,
        self_pid: u32,
        excluded_roots: &BTreeSet<u32>,
        job_cgroup: Option<&Path>,
        check_container_cgroup: bool,
    ) -> (BTreeSet<u32>, BTreeSet<u32>) {
        let mut children_of: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (&pid, info) in entries {
            children_of.entry(info.ppid).or_default().push(pid);
        }

        let mut excluded = BTreeSet::new();
        excluded.insert(self_pid);
        let mut queue: Vec<u32> = excluded_roots.iter().copied().collect();
        while let Some(pid) = queue.pop() {
            if excluded.insert(pid)
                && let Some(kids) = children_of.get(&pid)
            {
                queue.extend(kids.iter().copied());
            }
        }

        let mut excluded_pgrps = BTreeSet::new();
        for pid in &excluded {
            if let Some(info) = entries.get(pid) {
                excluded_pgrps.insert(info.pgrp);
            }
        }

        let mut targets = BTreeSet::new();
        let mut walk = vec![self_pid];
        while let Some(parent) = walk.pop() {
            if let Some(kids) = children_of.get(&parent) {
                for &kid in kids {
                    if !excluded.contains(&kid) && targets.insert(kid) {
                        walk.push(kid);
                    }
                }
            }
        }
        if self_pid == 1 {
            for &pid in entries.keys() {
                if !excluded.contains(&pid) {
                    targets.insert(pid);
                }
            }
            if check_container_cgroup {
                for pid in read_cgroup_pids(Path::new("/sys/fs/cgroup")) {
                    if !excluded.contains(&pid) {
                        targets.insert(pid);
                    }
                }
            }
        }
        if let Some(cg) = job_cgroup {
            for pid in read_cgroup_pids(cg) {
                if !excluded.contains(&pid) {
                    targets.insert(pid);
                }
            }
        }
        (targets, excluded_pgrps)
    }

    /// Send `SIGSTOP` then `SIGKILL` to all live build descendants without reaping
    /// `std::process::Child` handles that the caller still owns and is about to `wait()`.
    fn kill_live_descendants_once(
        job_cgroup: Option<&Path>,
        gateway_children: Option<&Mutex<BTreeSet<u32>>>,
    ) {
        let self_pid = std::process::id();
        if let Some(cg) = job_cgroup {
            let _ = fs::write(cg.join("cgroup.kill"), b"1");
        }
        // Hold the transport-children lock across scan -> SIGSTOP -> rescan -> SIGKILL so
        // concurrent gateway `curl` requests cannot spawn mid-scan and be misclassified as
        // build descendants.
        let guard = gateway_children.map(|lock| {
            lock.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let excluded_roots = guard.as_deref().cloned().unwrap_or_default();
        let Ok(entries) = scan_proc_entries() else {
            return;
        };
        let (mut targets, excluded_pgrps) = collect_descendants_and_excluded(
            &entries,
            self_pid,
            &excluded_roots,
            job_cgroup,
            false,
        );
        for &pid in &targets {
            if entries.get(&pid).is_none_or(|e| e.state != 'Z')
                && let Some(raw_pid) = pid_from_u32(pid)
            {
                let _ = kill_process(raw_pid, Signal::STOP);
            }
        }
        let rescan_entries = scan_proc_entries().unwrap_or(entries);
        let (rescan_targets, rescan_excluded_pgrps) = collect_descendants_and_excluded(
            &rescan_entries,
            self_pid,
            &excluded_roots,
            job_cgroup,
            false,
        );
        targets.extend(rescan_targets);
        let mut pgrps_to_kill = BTreeSet::new();
        for &pid in &targets {
            if rescan_entries.get(&pid).is_some_and(|e| e.state == 'Z') {
                continue;
            }
            if let Some(info) = rescan_entries.get(&pid)
                && info.pgrp > 0
                && !excluded_pgrps.contains(&info.pgrp)
                && !rescan_excluded_pgrps.contains(&info.pgrp)
            {
                pgrps_to_kill.insert(info.pgrp);
            }
            if let Some(raw_pid) = pid_from_u32(pid) {
                let _ = kill_process(raw_pid, Signal::KILL);
            }
        }
        for pgrp in pgrps_to_kill {
            if let Some(raw_pgrp) = pid_from_u32(pgrp) {
                let _ = kill_process_group(raw_pgrp, Signal::KILL);
            }
        }
        drop(guard);
    }

    /// Terminate and reap every surviving build descendant (including `setsid()` /
    /// double-forked orphans reparented via `PR_SET_CHILD_SUBREAPER` or container PID 1)
    /// and empty any delegated job cgroup before handoff or artifact publication.
    fn terminate_build_descendants(
        job_cgroup: Option<&Path>,
        gateway_children: Option<&Mutex<BTreeSet<u32>>>,
    ) -> Result<()> {
        let self_pid = std::process::id();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(cg) = job_cgroup {
                let _ = fs::write(cg.join("cgroup.kill"), b"1");
            }
            let mut no_kernel_children = false;
            if gateway_children.is_none() {
                no_kernel_children = loop {
                    match wait(WaitOptions::NOHANG) {
                        Ok(Some(_)) => {}
                        Err(rustix::io::Errno::CHILD) => break true,
                        Ok(None) | Err(_) => break false,
                    }
                };
            }

            // Hold the transport-children lock across scan -> SIGSTOP -> rescan -> SIGKILL -> reap
            // (releasing before sleeping) so concurrent gateway `curl` spawns can never race into
            // `rescan_entries` and get killed or reaped as build descendants.
            let guard = gateway_children.map(|lock| {
                lock.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            let excluded_roots = guard.as_deref().cloned().unwrap_or_default();
            let entries = scan_proc_entries()?;

            let (mut targets, excluded_pgrps) = collect_descendants_and_excluded(
                &entries,
                self_pid,
                &excluded_roots,
                job_cgroup,
                gateway_children.is_none(),
            );

            if gateway_children.is_some() {
                for &pid in &targets {
                    if entries.get(&pid).is_some_and(|e| e.ppid == self_pid)
                        && let Some(raw_pid) = pid_from_u32(pid)
                    {
                        let _ = waitpid(Some(raw_pid), WaitOptions::NOHANG);
                    }
                }
            }

            let cg_empty = job_cgroup.is_none_or(|cg| {
                read_cgroup_pids(cg)
                    .into_iter()
                    .all(|pid| pid == self_pid || excluded_roots.contains(&pid))
            });
            if targets.is_empty() && cg_empty && (gateway_children.is_some() || no_kernel_children)
            {
                if let Some(cg) = job_cgroup {
                    let _ = fs::remove_dir(cg);
                }
                return Ok(());
            }

            // Freeze live targets before killing so fast-forking descendants cannot outrun
            // signal delivery, then rescan once before delivering SIGKILL.
            for &pid in &targets {
                if entries.get(&pid).is_none_or(|e| e.state != 'Z')
                    && let Some(raw_pid) = pid_from_u32(pid)
                {
                    let _ = kill_process(raw_pid, Signal::STOP);
                }
            }

            let rescan_entries = scan_proc_entries().unwrap_or(entries);
            let (rescan_targets, rescan_excluded_pgrps) = collect_descendants_and_excluded(
                &rescan_entries,
                self_pid,
                &excluded_roots,
                job_cgroup,
                gateway_children.is_none(),
            );
            for &pid in &rescan_targets {
                if targets.insert(pid)
                    && rescan_entries.get(&pid).is_none_or(|e| e.state != 'Z')
                    && let Some(raw_pid) = pid_from_u32(pid)
                {
                    let _ = kill_process(raw_pid, Signal::STOP);
                }
            }

            let mut pgrps_to_kill = BTreeSet::new();
            for &pid in &targets {
                if let Some(info) = rescan_entries.get(&pid)
                    && info.pgrp > 0
                    && !excluded_pgrps.contains(&info.pgrp)
                    && !rescan_excluded_pgrps.contains(&info.pgrp)
                {
                    pgrps_to_kill.insert(info.pgrp);
                }
                if let Some(raw_pid) = pid_from_u32(pid) {
                    let _ = kill_process(raw_pid, Signal::KILL);
                }
            }
            for pgrp in pgrps_to_kill {
                if let Some(raw_pgrp) = pid_from_u32(pgrp) {
                    let _ = kill_process_group(raw_pgrp, Signal::KILL);
                }
            }

            if gateway_children.is_none() {
                while let Ok(Some(_)) = wait(WaitOptions::NOHANG) {}
            } else {
                for &pid in &targets {
                    if rescan_entries.get(&pid).is_some_and(|e| e.ppid == self_pid)
                        && let Some(raw_pid) = pid_from_u32(pid)
                    {
                        let _ = waitpid(Some(raw_pid), WaitOptions::NOHANG);
                    }
                }
            }
            drop(guard);

            if Instant::now() >= deadline {
                bail!(
                    "worker build left surviving descendant process(es) before handoff: {targets:?}"
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn execute(
        gateway: &Gateway<'_>,
        mut cmd: Command,
        output: &mut Output,
        listing: bool,
    ) -> Result<i32> {
        let mut running = gateway
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gateway.active()?;
        let mut child = cmd
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("spawn locked Nix dev shell")?;
        let pid = Pid::from_child(&child);
        let job_cgroup = create_job_cgroup(child.id());
        *running = Some(RunningJob {
            pid,
            cgroup: job_cgroup.clone(),
        });
        drop(running);
        let stdout = child.stdout.take().context("missing stdout pipe")?;
        let stderr = child.stderr.take().context("missing stderr pipe")?;
        let mut status: Option<io::Result<std::process::ExitStatus>> = None;
        let mut cleanup: Option<Result<()>> = None;
        let streamed = thread::scope(|scope| {
            let (tx, rx) = mpsc::sync_channel(8);
            let err = tx.clone();
            scope.spawn(move || pump(stdout, EventStreamKind::Stdout, &tx));
            scope.spawn(move || pump(stderr, EventStreamKind::Stderr, &err));
            // Monitor child exit concurrently with pipe draining so a background helper
            // that inherited stdout/stderr is terminated as soon as the main build exits
            // rather than holding the pumps open until client idle timeout.
            let waiter = scope.spawn(|| {
                let exit_status = child.wait();
                *gateway
                    .running
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                if let Some(cg) = job_cgroup.as_deref() {
                    let _ = fs::write(cg.join("cgroup.kill"), b"1");
                }
                let _ = kill_process_group(pid, Signal::KILL);
                let cleaned = terminate_build_descendants(
                    job_cgroup.as_deref(),
                    Some(&gateway.transport_children),
                );
                (exit_status, cleaned)
            });
            let result = rx.iter().try_for_each(|item| {
                let (stream, line) = item?;
                output.line(gateway, stream, line, listing)
            });
            drop(rx);
            if result.is_err() {
                if let Some(cg) = job_cgroup.as_deref() {
                    let _ = fs::write(cg.join("cgroup.kill"), b"1");
                }
                let _ = kill_process_group(pid, Signal::KILL);
                kill_live_descendants_once(
                    job_cgroup.as_deref(),
                    Some(&gateway.transport_children),
                );
            }
            let (exit_status, cleaned) = waiter
                .join()
                .map_err(|_| anyhow::anyhow!("worker child waiter thread panicked"))?;
            status = Some(exit_status);
            cleanup = Some(cleaned);
            result
        });
        streamed?;
        gateway.active()?;
        if let Some(cleaned) = cleanup {
            cleaned?;
        }
        Ok(status
            .context("missing worker child exit status")??
            .code()
            .unwrap_or(1))
    }

    // The supervisor and curl need the projected gateway token. Cargo,
    // including nix develop and all build descendants, must never see it.
    // Use an inherited kernel restriction; a missing Landlock ABI or
    // setpriv is a launch failure, not permission to run unrestricted.
    fn isolated_nix(paths: &WorkerPaths, token: &Path, helper: Option<&Path>) -> Result<Command> {
        let token = fs::canonicalize(token)?;
        let nix = fs::canonicalize(which::which("nix")?)?;
        let mut cmd = Command::new("setpriv");
        cmd.args(["--no-new-privs", "--landlock-access", "fs:read-file,refer"]);
        for dir in [
            "/nix", "/bin", "/lib", "/lib64", "/usr", "/etc", "/dev", "/proc", "/sys",
        ]
        .map(Path::new)
        .into_iter()
        .chain([paths.workspace_dir.as_path(), paths.state_dir.as_path()])
        {
            if !dir.is_dir() {
                continue;
            }
            let root = fs::canonicalize(dir)?;
            ensure!(
                !token.starts_with(&root),
                "worker token inside build-readable directory"
            );
            let rights = if dir == paths.state_dir || dir == paths.workspace_dir {
                "read-file,refer"
            } else {
                "read-file"
            };
            cmd.arg("--landlock-rule")
                .arg(format!("path-beneath:{rights}:{}", root.display()));
        }
        // A local build of the worker may live outside /nix. Allow only the
        // executable itself, never its parent directory or the gateway token.
        for executable in [nix.as_path()].into_iter().chain(helper) {
            ensure!(
                token != executable,
                "worker token cannot be the build executable"
            );
            cmd.arg("--landlock-rule")
                .arg(format!("path-beneath:read-file:{}", executable.display()));
        }
        cmd.arg("--").arg(nix);
        Ok(cmd)
    }

    fn publishes_artifacts(job: &Dispatch) -> bool {
        job.operation == OffloadOperation::CargoRun
            || (!job.operation.forbids_artifacts() && !job.outputs.is_empty())
    }

    // This runs under the same Landlock rules and in the same nix develop
    // invocation as Cargo. Never send shell variables or config text upstream.
    pub fn exec_artifact_build(args: &[std::ffi::OsString]) -> Result<()> {
        let configs = shell_cargo_configs()?;
        let mut env = BTreeMap::new();
        for (key, value) in std::env::vars_os() {
            let Some(name) = key.to_str() else { continue };
            if ARTIFACT_ARCHES
                .iter()
                .any(|arch| env_rustflags_key_applies_to_arch(name, arch))
            {
                env.insert(
                    name.to_owned(),
                    value
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("non-UTF-8 rustflags"))?,
                );
            }
        }
        let mut report = ShellCpu::new();
        for arch in ARTIFACT_ARCHES {
            // A valid flag on one architecture can be unmapped on the other.
            report.insert(
                arch.to_owned(),
                derive_rustflags_cpu_features(arch, &configs, &env).ok(),
            );
        }
        writeln!(
            io::stdout().lock(),
            "{CPU_REPORT}{}",
            serde_json::to_string(&report)?
        )?;
        Err(Command::new("cargo").arg("build").args(args).exec()).context("exec cargo build")
    }

    const ARTIFACT_ARCHES: [&str; 2] = ["x86_64", "aarch64"];

    fn cargo_command(
        paths: &WorkerPaths,
        token: &Path,
        shell: &Shell,
        job: &Dispatch,
        listing: bool,
    ) -> Result<Command> {
        let helper = publishes_artifacts(job)
            .then(std::env::current_exe)
            .transpose()?;
        let mut cmd = isolated_nix(paths, token, helper.as_deref())?;
        cmd.current_dir(&shell.cwd)
            .env_clear()
            .envs(&shell.env)
            .env("TMPDIR", paths.build_dir())
            .args(["develop", "--no-update-lock-file", "--no-write-lock-file"])
            .arg(format!("path:{}", paths.workspace_dir.display()))
            .args(["--command", "env"])
            .arg(format!("CARGO_TARGET_DIR={}", paths.target_dir().display()))
            .arg(format!(
                "CARGO_BUILD_BUILD_DIR={}",
                paths.build_dir().display()
            ));
        let nextest = job.operation == OffloadOperation::CargoNextest;
        if nextest {
            cmd.arg("NEXTEST_EXPERIMENTAL_LIBTEST_JSON=1");
        }
        let mut args = shell.argv.iter();
        match job.operation {
            OffloadOperation::CargoBuild | OffloadOperation::CargoRun => {
                if let Some(helper) = helper {
                    cmd.arg(helper).args(["worker-build", "--"]);
                } else {
                    cmd.args(["cargo", "build"]);
                }
            }
            OffloadOperation::CargoCheck => {
                cmd.args(["cargo", "check"]);
            }
            OffloadOperation::CargoClippy => {
                cmd.args(["cargo", "clippy"]);
            }
            OffloadOperation::CargoNextest => {
                ensure!(
                    args.next().is_some_and(|s| s == "run"),
                    "expected nextest run"
                );
                cmd.args(["cargo", "nextest", if listing { "list" } else { "run" }]);
            }
        }
        cmd.arg("--locked");
        let nextest_no_run = nextest && nextest_is_compile_only(&shell.argv);
        if nextest && !listing && !nextest_no_run {
            cmd.args(["--message-format=libtest-json-plus", "--no-tests=fail"]);
        } else if nextest && listing {
            cmd.arg("--message-format=json");
        } else if !nextest {
            if let Some(explicit_json) = explicit_json_message_format(&shell.argv) {
                cmd.arg(format!("--message-format={explicit_json}"));
            } else {
                cmd.arg("--message-format=json");
            }
        }
        while let Some(arg) = args.next() {
            if arg == "--" {
                if job.operation != OffloadOperation::CargoRun {
                    cmd.arg(arg).args(args);
                }
                break;
            }
            let flag = arg.split('=').next().unwrap_or_default();
            if flag == "--locked" {
                continue;
            }
            let is_run_only_value_flag = matches!(
                flag,
                "--test-threads"
                    | "--jobs"
                    | "-j"
                    | "--retries"
                    | "--flaky-result"
                    | "--max-fail"
                    | "--status-level"
                    | "--final-status-level"
                    | "--failure-output"
                    | "--success-output"
                    | "--max-progress-running"
                    | "--stress-count"
                    | "--stress-duration"
                    | "--rerun"
                    | "-R"
                    | "--debugger"
                    | "--tracer"
                    | "--message-format-version"
                    | "--show-progress"
            );
            let is_run_only_short_attached = (arg.starts_with("-j") && arg.len() > 2)
                || (arg.starts_with("-R") && arg.len() > 2);
            if matches!(flag, "--message-format" | "--no-tests")
                || (listing && is_run_only_value_flag)
            {
                if !arg.contains('=') {
                    args.next().context("missing Cargo option value")?;
                }
                continue;
            }
            if listing
                && (is_run_only_short_attached
                    || matches!(
                        flag,
                        "--fail-fast"
                            | "--no-fail-fast"
                            | "--ff"
                            | "--nff"
                            | "--no-capture"
                            | "--nocapture"
                            | "--no-run"
                            | "--hide-progress-bar"
                            | "--no-input-handler"
                            | "--no-output-indent"
                    ))
            {
                continue;
            }
            if listing {
                let filter_val = if arg == "-E" || arg == "--filterset" {
                    args.as_slice().first().map(|s| (s.as_str(), true))
                } else if let Some(v) = arg
                    .strip_prefix("--filterset=")
                    .or_else(|| arg.strip_prefix("-E="))
                {
                    Some((v, false))
                } else if arg.starts_with("-E") && arg.len() > 2 {
                    Some((&arg[2..], false))
                } else {
                    None
                };
                if let Some((expr, consumes_next)) = filter_val
                    && let Some(tf) = job.test_filter.as_ref()
                    && (tf["effectiveFilterExpr"] == expr
                        || tf["excludeExpr"] == expr
                        || tf["filterExpr"] == expr)
                {
                    if consumes_next {
                        args.next();
                    }
                    if let Some(user_expr) = tf["userFilterExpr"].as_str().filter(|s| !s.is_empty())
                    {
                        cmd.args(["-E", user_expr]);
                    }
                    continue;
                }
            }
            cmd.arg(arg);
        }
        Ok(cmd)
    }
    fn explicit_json_message_format(argv: &[String]) -> Option<String> {
        let mut formats = Vec::new();
        let mut iter = argv.iter();
        while let Some(arg) = iter.next() {
            if arg == "--" {
                break;
            }
            let raw = if arg == "--message-format" {
                iter.next().map(String::as_str)
            } else {
                arg.strip_prefix("--message-format=")
            };
            if let Some(val) = raw {
                for item in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    formats.push(item.to_owned());
                }
            }
        }
        formats
            .iter()
            .any(|f| f == "json" || f.starts_with("json-"))
            .then(|| formats.join(","))
    }

    fn has_quiet_flag(argv: &[String]) -> bool {
        argv.iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| a == "-q" || a == "--quiet")
    }

    fn target_table_applies_to_arch(target_key: &str, arch: &str) -> bool {
        let key = target_key.trim();
        if key.starts_with("cfg(") {
            // Cargo cfgs can nest negations and disjunctions. Treat every cfg
            // table as potentially active rather than guessing from whitespace.
            return true;
        }
        key.split('-')
            .next()
            .is_some_and(|triple_arch| triple_arch == arch)
    }

    fn env_rustflags_key_applies_to_arch(key: &str, arch: &str) -> bool {
        if matches!(
            key,
            "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS" | "CARGO_BUILD_RUSTFLAGS"
        ) {
            return true;
        }
        if let Some(rest) = key
            .strip_prefix("CARGO_TARGET_")
            .and_then(|s| s.strip_suffix("_RUSTFLAGS"))
        {
            let lower = rest.to_ascii_lowercase();
            return lower.starts_with(&format!("{arch}_"));
        }
        false
    }

    fn push_toml_rustflags(item: &toml_edit::Item, out: &mut Vec<String>) {
        if let Some(arr) = item.as_array() {
            for val in arr {
                if let Some(s) = val.as_str() {
                    out.push(s.to_owned());
                }
            }
        } else if let Some(s) = item.as_str() {
            out.extend(s.split_whitespace().map(str::to_owned));
        }
    }

    fn push_env_rustflags(key: &str, value: &str, out: &mut Vec<String>) {
        if key == "CARGO_ENCODED_RUSTFLAGS" {
            out.extend(
                value
                    .split('\x1f')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            );
        } else {
            out.extend(value.split_whitespace().map(str::to_owned));
        }
    }

    fn collect_effective_rustflags(
        arch: &str,
        cargo_configs: &[toml_edit::DocumentMut],
        env: &BTreeMap<String, String>,
    ) -> Vec<String> {
        let mut flags = Vec::new();
        for doc in cargo_configs {
            if let Some(rf) = doc
                .get("build")
                .and_then(toml_edit::Item::as_table_like)
                .and_then(|t| t.get("rustflags"))
            {
                push_toml_rustflags(rf, &mut flags);
            }
            if let Some(targets) = doc.get("target").and_then(toml_edit::Item::as_table_like) {
                for (tkey, titem) in targets.iter() {
                    if target_table_applies_to_arch(tkey, arch)
                        && let Some(rf) = titem.as_table_like().and_then(|t| t.get("rustflags"))
                    {
                        push_toml_rustflags(rf, &mut flags);
                    }
                }
            }
            if let Some(env_tbl) = doc.get("env").and_then(toml_edit::Item::as_table_like) {
                for (key, item) in env_tbl.iter() {
                    if env_rustflags_key_applies_to_arch(key, arch) {
                        let val = item.as_str().or_else(|| {
                            item.as_table_like()
                                .and_then(|t| t.get("value"))
                                .and_then(toml_edit::Item::as_str)
                        });
                        if let Some(v) = val {
                            push_env_rustflags(key, v, &mut flags);
                        }
                    }
                }
            }
        }
        for (key, value) in env {
            if env_rustflags_key_applies_to_arch(key, arch) {
                push_env_rustflags(key, value, &mut flags);
            }
        }
        flags
    }

    fn map_target_cpu_features(arch: &str, raw_cpu: &str) -> Result<&'static [&'static str]> {
        let cpu = raw_cpu.trim().to_ascii_lowercase().replace('_', "-");
        match (arch, cpu.as_str()) {
            ("x86_64", "generic" | "x86-64" | "x86-64-v1") | ("aarch64", "generic" | "armv8-a") => {
                Ok(&[])
            }
            ("x86_64", "x86-64-v2") => Ok(&[
                "cx16", "lahf_lm", "popcnt", "pni", "ssse3", "sse4_1", "sse4_2",
            ]),
            ("x86_64", "x86-64-v3") => Ok(&[
                "cx16", "lahf_lm", "popcnt", "pni", "ssse3", "sse4_1", "sse4_2", "avx", "avx2",
                "bmi1", "bmi2", "f16c", "fma", "abm", "movbe", "xsave",
            ]),
            ("x86_64", "x86-64-v4") => Ok(&[
                "cx16", "lahf_lm", "popcnt", "pni", "ssse3", "sse4_1", "sse4_2", "avx", "avx2",
                "bmi1", "bmi2", "f16c", "fma", "abm", "movbe", "xsave", "avx512f", "avx512bw",
                "avx512cd", "avx512dq", "avx512vl",
            ]),
            _ => bail!(
                "refusing to publish {arch} artifact compiled with non-portable or unmapped target-cpu=`{raw_cpu}`; use a portable baseline (or x86-64-v2..v4) or build locally"
            ),
        }
    }

    fn map_target_feature(arch: &str, raw_feat: &str) -> Result<Option<&'static str>> {
        let feat = raw_feat.trim().to_ascii_lowercase();
        if feat == "crt-static" {
            return Ok(None);
        }
        match (arch, feat.as_str()) {
            ("x86_64", "sse" | "sse2" | "fxsr") | ("aarch64", "neon" | "fp-armv8" | "asimd") => {
                Ok(None)
            }
            ("x86_64", "sse3") => Ok(Some("pni")),
            ("x86_64", "ssse3") => Ok(Some("ssse3")),
            ("x86_64", "sse4.1" | "sse4_1") => Ok(Some("sse4_1")),
            ("x86_64", "sse4.2" | "sse4_2") => Ok(Some("sse4_2")),
            ("x86_64", "sse4a") => Ok(Some("sse4a")),
            ("x86_64", "cmpxchg16b") => Ok(Some("cx16")),
            ("x86_64", "lahfsahf") => Ok(Some("lahf_lm")),
            ("x86_64", "popcnt") => Ok(Some("popcnt")),
            ("x86_64", "lzcnt") => Ok(Some("abm")),
            ("x86_64", "movbe") => Ok(Some("movbe")),
            ("x86_64", "xsave") => Ok(Some("xsave")),
            ("x86_64", "avx") => Ok(Some("avx")),
            ("x86_64", "avx2") => Ok(Some("avx2")),
            ("x86_64", "fma") => Ok(Some("fma")),
            ("x86_64", "f16c") => Ok(Some("f16c")),
            ("x86_64", "bmi1") => Ok(Some("bmi1")),
            ("x86_64", "bmi2") => Ok(Some("bmi2")),
            ("x86_64" | "aarch64", "aes") => Ok(Some("aes")),
            ("x86_64", "pclmulqdq") => Ok(Some("pclmulqdq")),
            ("x86_64", "sha") => Ok(Some("sha_ni")),
            ("x86_64", "rdrand") => Ok(Some("rdrand")),
            ("x86_64", "rdseed") => Ok(Some("rdseed")),
            ("x86_64", "adx") => Ok(Some("adx")),
            ("x86_64", "avx512f") => Ok(Some("avx512f")),
            ("x86_64", "avx512bw") => Ok(Some("avx512bw")),
            ("x86_64", "avx512cd") => Ok(Some("avx512cd")),
            ("x86_64", "avx512dq") => Ok(Some("avx512dq")),
            ("x86_64", "avx512vl") => Ok(Some("avx512vl")),
            ("x86_64", "avx512ifma") => Ok(Some("avx512ifma")),
            ("x86_64", "avx512vbmi") => Ok(Some("avx512vbmi")),
            ("x86_64", "avx512vbmi2") => Ok(Some("avx512vbmi2")),
            ("x86_64", "avx512vnni") => Ok(Some("avx512_vnni")),
            ("x86_64", "avx512bitalg") => Ok(Some("avx512_bitalg")),
            ("x86_64", "avx512vpopcntdq") => Ok(Some("avx512_vpopcntdq")),
            ("x86_64", "vaes") => Ok(Some("vaes")),
            ("x86_64", "vpclmulqdq") => Ok(Some("vpclmulqdq")),
            ("x86_64", "gfni") => Ok(Some("gfni")),
            ("aarch64", "sha2") => Ok(Some("sha2")),
            ("aarch64", "sha3") => Ok(Some("sha3")),
            ("aarch64", "crc") => Ok(Some("crc32")),
            ("aarch64", "lse") => Ok(Some("atomics")),
            ("aarch64", "dotprod") => Ok(Some("asimddp")),
            ("aarch64", "fp16") => Ok(Some("fphp")),
            ("aarch64", "rcpc") => Ok(Some("lrcpc")),
            ("aarch64", "sve") => Ok(Some("sve")),
            ("aarch64", "sve2") => Ok(Some("sve2")),
            ("aarch64", "bf16") => Ok(Some("bf16")),
            ("aarch64", "i8mm") => Ok(Some("i8mm")),
            ("aarch64", "sm4") => Ok(Some("sm4")),
            _ => bail!(
                "refusing to publish {arch} artifact compiled with unmapped target-feature `+{raw_feat}`"
            ),
        }
    }

    fn derive_rustflags_cpu_features(
        arch: &str,
        cargo_configs: &[toml_edit::DocumentMut],
        env: &BTreeMap<String, String>,
    ) -> Result<Vec<String>> {
        let flags = collect_effective_rustflags(arch, cargo_configs, env);
        let mut features = BTreeSet::new();
        let mut iter = flags.iter();
        while let Some(flag) = iter.next() {
            let codegen_arg = if flag == "-C" || flag == "--codegen" {
                iter.next().map(String::as_str)
            } else if let Some(rest) = flag.strip_prefix("-C") {
                Some(rest)
            } else {
                flag.strip_prefix("--codegen=")
            };
            let Some(cg) = codegen_arg else {
                continue;
            };
            if let Some(cpu) = cg
                .strip_prefix("target-cpu=")
                .or_else(|| cg.strip_prefix("target_cpu="))
            {
                for feat in map_target_cpu_features(arch, cpu)? {
                    features.insert((*feat).to_owned());
                }
            } else if let Some(spec) = cg
                .strip_prefix("target-feature=")
                .or_else(|| cg.strip_prefix("target_feature="))
            {
                for item in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    if let Some(enabled) = item.strip_prefix('+') {
                        if let Some(mapped) = map_target_feature(arch, enabled)? {
                            features.insert(mapped.to_owned());
                        }
                    } else if !item.starts_with('-') {
                        bail!(
                            "refusing to publish {arch} artifact with malformed target-feature entry `{item}`"
                        );
                    }
                }
            }
        }
        Ok(features.into_iter().collect())
    }

    // Combine dispatch-requested features, effective compilation rustflags
    // (`target-cpu` / `target-feature`), and optional GNU_PROPERTY_X86_ISA_1_NEEDED
    // ELF notes into the Linux `/proc/cpuinfo` flag names checked by HostRuntimeSpec.
    fn cpu_features(bytes: &[u8], requested: &[String], derived: &[String]) -> Result<Vec<String>> {
        use goblin::elf::{Elf, header, note};
        let elf = Elf::parse(bytes)?;
        ensure!(
            matches!(elf.header.e_type, header::ET_EXEC | header::ET_DYN) && elf.entry != 0,
            "not an executable ELF"
        );
        let mut features: BTreeSet<_> = requested.iter().chain(derived.iter()).cloned().collect();
        if elf.header.e_machine == header::EM_X86_64 {
            for item in elf.iter_note_headers(bytes).into_iter().flatten() {
                let note = item?;
                if note.name != "GNU" || note.n_type != note::NT_GNU_PROPERTY_TYPE_0 {
                    continue;
                }
                let mut desc = note.desc;
                while !desc.is_empty() {
                    let (head, data) = desc.split_at_checked(8).context("short GNU property")?;
                    let kind = u32::from_le_bytes(head[..4].try_into()?);
                    let len = u32::from_le_bytes(head[4..].try_into()?) as usize;
                    desc = data
                        .get(len.next_multiple_of(8)..)
                        .context("short GNU property data")?;
                    if kind != 0xc000_8002 {
                        continue;
                    }
                    ensure!(len == 4, "invalid x86 ISA property");
                    let levels = u32::from_le_bytes(data[..4].try_into()?);
                    ensure!(levels & !15 == 0, "unknown x86 ISA requirement");
                    if levels >= 2 {
                        features.extend(
                            [
                                "cx16", "lahf_lm", "popcnt", "pni", "ssse3", "sse4_1", "sse4_2",
                            ]
                            .map(String::from),
                        );
                    }
                    if levels >= 4 {
                        features.extend(
                            [
                                "avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "abm", "movbe",
                                "xsave",
                            ]
                            .map(String::from),
                        );
                    }
                    if levels >= 8 {
                        features.extend(
                            ["avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl"]
                                .map(String::from),
                        );
                    }
                }
            }
        }
        Ok(features.into_iter().collect())
    }

    fn upload(
        gateway: &Gateway<'_>,
        paths: &WorkerPaths,
        job: &Dispatch,
        output: &Output,
        path: &Path,
    ) -> Result<ArtifactDescriptor> {
        let target = paths.target_dir();
        let rel = path
            .strip_prefix(&target)
            .context("Cargo executable outside worker target")?;
        ensure!(
            path.canonicalize()? == path
                && rel
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                && rel.parent().is_none_or(|parent| {
                    parent.components().all(|c| {
                        c.as_os_str().to_str().is_some_and(|s| {
                            !matches!(s, "deps" | ".fingerprint" | "incremental" | "build" | "out")
                        })
                    })
                }),
            "unsafe artifact path: {}",
            path.display()
        );
        let file = open_regular(path)?;
        let meta = file.metadata()?;
        ensure!(
            meta.permissions().mode() & 0o111 != 0 && meta.len() <= DEFAULT_MAX_STREAM_BYTES,
            "invalid executable artifact"
        );
        let mut bytes = Vec::with_capacity(usize::try_from(meta.len())?);
        file.take(meta.len() + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == meta.len(),
            "artifact changed during inspection"
        );
        let elf = inspect_elf_bytes(&bytes)?;
        ensure!(elf.is_64 && elf.little_endian, "unsupported ELF ABI");
        if job.operation == OffloadOperation::CargoRun {
            for needed in &elf.needed {
                if output.shared_libs.contains(needed) {
                    bail!(
                        "refusing to publish cargo-run executable `{}`: depends on build-produced shared library `{needed}` not shipped to client",
                        path.display()
                    );
                }
            }
        }
        let arch = match elf.machine {
            goblin::elf::header::EM_X86_64 => "x86_64",
            goblin::elf::header::EM_AARCH64 => "aarch64",
            _ => bail!("unsupported ELF architecture"),
        };
        let required = output
            .shell_cpu
            .as_ref()
            .context("missing CPU report from locked dev shell")?
            .get(arch)
            .and_then(Option::as_ref)
            .context("refusing to publish artifact with unmapped target-cpu or target-feature")?;
        let descriptor = ArtifactDescriptor {
            name: rel
                .file_name()
                .and_then(|n| n.to_str())
                .context("invalid artifact name")?
                .to_owned(),
            rel_path: rel.to_str().context("invalid artifact path")?.to_owned(),
            sha256: sha256_hex(&bytes),
            size: bytes.len() as u64,
            elf_interp: elf.interpreter,
            nix_store_requisites: elf.nix_store_roots.into_iter().collect(),
            system: Some(format!("{arch}-linux")),
            arch: Some(arch.to_owned()),
            required_cpu_features: cpu_features(&bytes, &job.required_cpu_features, required)?,
            // Only the gateway can attest the request principal.
            owner: None,
            signature: None,
        };
        gateway.request(
            "PUT",
            &format!("artifacts/{}", descriptor.sha256),
            &bytes,
            64 * 1024,
        )?;
        Ok(descriptor)
    }

    fn build(
        gateway: &Gateway<'_>,
        paths: &WorkerPaths,
        journal_dir: &Path,
        job: &Dispatch,
        terminal: &mut TerminalResult,
        handoff: &mut Option<TrustedHandoff>,
    ) -> Result<()> {
        let source = sources(gateway, job, paths, journal_dir)?;
        let key = affinity(job, &source);
        terminal
            .toolchain_digest
            .clone_from(&key.toolchain_dev_shell_digest);
        let (stamp, activated_state) =
            reconstruct(gateway, job, paths, journal_dir, &source, &key)?;
        *handoff = Some(TrustedHandoff {
            state: activated_state,
            affinity: key,
        });
        let shell = prepare(paths, job, stamp)?;
        let mut output = Output {
            expect_cpu_report: publishes_artifacts(job),
            consume_internal_cargo_json: job.operation == OffloadOperation::CargoRun
                && explicit_json_message_format(&shell.argv).is_none(),
            quiet_cargo_run: job.operation == OffloadOperation::CargoRun
                && has_quiet_flag(&shell.argv),
            ..Output::default()
        };
        let nextest_no_run =
            job.operation == OffloadOperation::CargoNextest && nextest_is_compile_only(&shell.argv);
        if job.operation == OffloadOperation::CargoNextest && !nextest_no_run {
            let list = cargo_command(paths, &gateway.args.token_file, &shell, job, true)?;
            let exit = execute(gateway, list, &mut output, true)?;
            ensure!(exit == 0, "nextest list failed with exit {exit}");
            output.listed = parse_nextest_list_json(&output.inventory)?;
        }
        let cmd = cargo_command(paths, &gateway.args.token_file, &shell, job, false)?;
        let exit = execute(gateway, cmd, &mut output, false)?;
        if job.operation == OffloadOperation::CargoNextest {
            terminal.report_json = Some(if nextest_no_run {
                json!({
                    "compileOnly": true,
                    "executedRemote": [],
                })
            } else {
                json!({
                    "nextestListJson": output.inventory,
                    "executedRemote": output.executed,
                })
            });
        }
        if exit == 0 && output.expect_cpu_report {
            ensure!(
                job.operation != OffloadOperation::CargoRun || !output.executables.is_empty(),
                "cargo run produced no executable"
            );
            let artifacts = output
                .executables
                .iter()
                .map(|p| upload(gateway, paths, job, &output, p))
                .collect::<Result<Vec<_>>>()?;
            terminal.artifacts = artifacts;
        }
        terminal.exit_code = exit;
        if exit == 0 {
            terminal.state = RequestState::Succeeded;
        }
        Ok(())
    }

    fn supervise(
        gateway: &Gateway<'_>,
        paths: &WorkerPaths,
        journal_dir: &Path,
        job: &Dispatch,
    ) -> Result<()> {
        gateway.heartbeat()?;
        let mut hash = Sha256::new();
        io::copy(&mut File::open("/proc/self/exe")?, &mut hash)?;
        let mut terminal = TerminalResult {
            manifest_digest: job.manifest_digest.clone(),
            pod_uid: gateway.args.pod_uid.clone(),
            exit_code: 1,
            state: RequestState::Failed,
            toolchain_digest: String::new(),
            worker_digest: hex_lower(&hash.finalize()),
            sandboxed: job.sandboxed,
            advisory: !job.sandboxed,
            peak_rss_bytes: 0,
            artifacts: Vec::new(),
            realized_paths: Vec::new(),
            report_json: None,
        };
        let mut handoff: Option<TrustedHandoff> = None;
        let scope_result = thread::scope(|scope| -> Result<_> {
            let (stop, rx) = mpsc::channel::<()>();
            let heartbeat = scope.spawn(move || {
                let mut last_hb = Instant::now();
                loop {
                    if gateway.revoked.load(Ordering::Acquire) {
                        gateway.revoke();
                        bail!("worker lease revoked or interrupted");
                    }
                    match rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if last_hb.elapsed() >= Duration::from_secs(15) {
                                if let Err(error) = gateway.heartbeat() {
                                    gateway.revoke();
                                    return Err(error);
                                }
                                last_hb = Instant::now();
                            }
                        }
                    }
                }
            });
            let result = build(
                gateway,
                paths,
                journal_dir,
                job,
                &mut terminal,
                &mut handoff,
            );
            drop(stop);
            heartbeat
                .join()
                .map_err(|_| anyhow::anyhow!("heartbeat thread panicked"))??;
            gateway.active()?;
            Ok(result)
        });
        let reconstructor =
            WorkerReconstructor::with_journal_dir(paths.clone(), journal_dir.to_path_buf());
        // Heartbeat thread has joined; terminate and verify every build descendant
        // is gone before checking or updating the handoff journal.
        let descendants_res = terminate_build_descendants(None, None);
        let mut result = match scope_result {
            Ok(build_res) => build_res,
            Err(err) => {
                if let Some(trusted) = handoff.as_ref() {
                    if descendants_res.is_err() {
                        let _ = reconstructor
                            .invalidate_and_mark_unclean(&trusted.state, &trusted.affinity);
                    } else {
                        let _ = reconstructor.verify_journal_or_invalidate_on_error(
                            &trusted.state,
                            &trusted.affinity,
                        );
                    }
                }
                return Err(err);
            }
        };
        if let Err(err) = descendants_res {
            if let Some(trusted) = handoff.as_ref() {
                let _ =
                    reconstructor.invalidate_and_mark_unclean(&trusted.state, &trusted.affinity);
            }
            terminal.state = RequestState::Failed;
            terminal.exit_code = 1;
            terminal.artifacts.clear();
            result = Err(err);
        }
        if result.is_ok() {
            let completion = (|| -> Result<()> {
                gateway.heartbeat()?;
                terminate_build_descendants(None, None)?;
                let trusted = handoff
                    .as_ref()
                    .context("missing trusted worker activation handoff")?;
                ensure!(
                    trusted.state.lease.generation == job.generation
                        && trusted.state.lease.pod_uid == gateway.args.pod_uid
                        && trusted.state.lease.claim_id == job.claim_id
                        && trusted.state.manifest_digest == job.manifest_digest,
                    "lost worker lease before completion"
                );
                let receipt = reconstructor.record_build_completed_verified(
                    &trusted.state,
                    &trusted.affinity,
                    &SystemWorkerClock,
                )?;
                let handoff_json = serde_json::to_value(&receipt.report)?;
                match &mut terminal.report_json {
                    Some(Value::Object(map)) => {
                        map.insert("cleanHandoff".to_owned(), handoff_json);
                    }
                    None => {
                        terminal.report_json = Some(json!({ "cleanHandoff": handoff_json }));
                    }
                    Some(_) => {}
                }
                Ok(())
            })();
            if let Err(error) = completion {
                if let Some(trusted) = handoff.as_ref() {
                    let _ = reconstructor
                        .invalidate_and_mark_unclean(&trusted.state, &trusted.affinity);
                }
                terminal.state = RequestState::Failed;
                terminal.exit_code = 1;
                terminal.artifacts.clear();
                result = Err(error);
            }
        } else if let Some(trusted) = handoff.as_ref() {
            let _ = reconstructor
                .verify_journal_or_invalidate_on_error(&trusted.state, &trusted.affinity);
        }
        if let Err(error) = &result {
            gateway.event(
                EventStreamKind::Stderr,
                &Value::String(format!("{error:#}")),
            )?;
        }
        terminal.peak_rss_bytes = fs::read_to_string("/sys/fs/cgroup/memory.peak")
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or_default();
        gateway.post("complete", &terminal)?;
        result
    }

    fn resolve_env_string(cli: Option<&String>, env_key: &str) -> Result<String> {
        if let Some(value) = cli {
            return Ok(value.clone());
        }
        std::env::var(env_key).with_context(|| format!("missing required CLI flag or {env_key}"))
    }

    fn resolve_env_path(cli: Option<&PathBuf>, env_key: &str) -> Result<PathBuf> {
        if let Some(value) = cli {
            return Ok(value.clone());
        }
        let raw = std::env::var_os(env_key)
            .with_context(|| format!("missing required CLI flag or {env_key}"))?;
        ensure!(!raw.is_empty(), "{env_key} must not be empty");
        Ok(PathBuf::from(raw))
    }

    fn resolve_worker_dispatch(args: &WorkerArgs) -> Result<(ResolvedWorkerArgs, Dispatch)> {
        let gateway_url = resolve_env_string(args.gateway_url.as_ref(), "CANIX_GATEWAY_URL")?;
        let tls_ca_cert = resolve_env_path(args.tls_ca_cert.as_ref(), "CANIX_TLS_CA_CERT")?;
        let pod_uid = resolve_env_string(args.pod_uid.as_ref(), "CANIX_POD_UID")?;
        let token_file = resolve_env_path(args.token_file.as_ref(), "CANIX_WORKER_TOKEN_FILE")?;
        let request_file = match args.request_file.as_ref() {
            Some(path) => path.clone(),
            None => match std::env::var_os("CANIX_REQUEST_FILE") {
                Some(raw) if !raw.is_empty() => PathBuf::from(raw),
                _ => token_file.with_file_name("request.json"),
            },
        };
        let authority = gateway_url
            .trim_end_matches('/')
            .strip_prefix("https://")
            .context("gateway requires HTTPS")?;
        ensure!(
            !authority.is_empty()
                && !authority.contains(['/', '@', '?', '#', '\\'])
                && !authority.contains(char::is_whitespace),
            "expected HTTPS gateway origin"
        );
        let token = read_regular_file_bounded(&token_file, 64 * 1024)?;
        ensure!(
            !token.trim().is_empty()
                && token
                    .trim()
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._~+/=".contains(&c)),
            "invalid worker token"
        );
        drop(token);
        let job: Dispatch = serde_json::from_str(&read_regular_file_bounded(
            &request_file,
            DEFAULT_MAX_BLOB_BYTES,
        )?)
        .context("read projected worker request.json")?;
        let request_id = match args.request_id.as_ref() {
            Some(id) => id.clone(),
            None => match std::env::var("CANIX_REQUEST_ID") {
                Ok(id) if !id.is_empty() => id,
                _ => job.request_id.clone(),
            },
        };
        let generation = match args.generation {
            Some(gen_id) => gen_id,
            None => match std::env::var("CANIX_GENERATION") {
                Ok(raw) if !raw.is_empty() => raw
                    .parse::<u64>()
                    .context("invalid CANIX_GENERATION value")?,
                _ => job.generation,
            },
        };
        ensure!(
            safe_id(&request_id) && safe_id(&pod_uid) && generation > 0,
            "invalid worker identity"
        );
        ensure!(
            job.request_id == request_id
                && job.generation == generation
                && job.pod_uid.as_ref().is_none_or(|uid| uid == &pod_uid)
                && job
                    .system
                    .as_ref()
                    .is_none_or(|s| s == &current_nix_system())
                && !job.claim_id.is_empty(),
            "worker dispatch identity mismatch"
        );
        Ok((
            ResolvedWorkerArgs {
                gateway_url,
                tls_ca_cert,
                request_id,
                generation,
                pod_uid,
                token_file,
            },
            job,
        ))
    }

    fn resolve_journal_dir(args: &WorkerArgs, paths: &WorkerPaths) -> Result<PathBuf> {
        let dir = match args.journal_dir.as_ref() {
            Some(path) => path.clone(),
            None => match std::env::var_os("CANIX_WORKER_JOURNAL_DIR") {
                Some(raw) if !raw.is_empty() => PathBuf::from(raw),
                _ => paths.state_dir.clone(),
            },
        };
        directory(&dir)?;
        ensure!(
            !dir.starts_with(&paths.workspace_dir) && !paths.workspace_dir.starts_with(&dir),
            "worker journal dir must be disjoint from workspace"
        );
        for sub in ["target", "build", "home", "cache", "cargo-projected"] {
            let sub_path = paths.state_dir.join(sub);
            ensure!(
                !dir.starts_with(&sub_path),
                "worker journal dir must not reside inside job-writable `{sub}`"
            );
        }
        Ok(dir)
    }

    pub(crate) fn run(args: &WorkerArgs) -> Result<()> {
        // Block same-UID build children from ptrace-ing the supervisor or reading
        // `/proc/$PPID/{mem,environ,fd}`, and become child subreaper so double-forked
        // or `setsid()` build descendants are always reparented to this worker.
        set_dumpable_behavior(DumpableBehavior::NotDumpable)
            .context("disable worker dumpable flag")?;
        set_child_subreaper(Some(getpid())).context("enable worker child subreaper")?;
        let (resolved, job) = resolve_worker_dispatch(args)?;
        let repo = job
            .repo_id
            .rsplit('/')
            .next()
            .context("missing repo name")?;
        ensure!(safe_id(repo), "invalid worker repo name");
        let paths = WorkerPaths {
            workspace_dir: args.workspace.join(repo),
            state_dir: args.state_root.clone(),
        };
        ensure!(
            !paths.workspace_dir.starts_with(&paths.state_dir)
                && !paths.state_dir.starts_with(&paths.workspace_dir),
            "workspace and state must be disjoint"
        );
        directory(&paths.state_dir)?;
        let journal_dir = resolve_journal_dir(args, &paths)?;
        // Hold the volume through command execution and publication, not just
        // while the reconstructor updates its per-activation journal.
        let volume = File::open(&paths.state_dir)?;
        volume
            .try_lock()
            .context("another worker owns this volume")?;
        directory(&paths.workspace_dir)?;
        let revoked = Arc::new(AtomicBool::new(false));
        let _sig_guards = crate::offload::SignalGuards::install(&revoked)?;
        let gateway = Gateway {
            args: &resolved,
            revoked,
            running: Mutex::new(None),
            transport_children: Mutex::new(BTreeSet::new()),
        };
        supervise(&gateway, &paths, &journal_dir, &job)
    }
}
