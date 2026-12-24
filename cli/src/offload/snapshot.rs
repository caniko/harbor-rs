//! Source integrity scanner and content-addressed zstd delta blob builder (§4.2).
//!
//! Enumerates tracked Git worktree files (including staged/unstaged modifications,
//! deletions, and clean verified submodule trees) plus explicitly requested
//! non-ignored `--include-untracked` paths, surfacing omitted untracked candidates
//! to stderr before staging. Refuses secrets, escaping/chained symlinks,
//! special/device files, unresolved Git LFS pointers, and unverified gitlinks even
//! when tracked.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::offload::wire::{
    BlobRecord, SourceEntryKind, SourceManifestEntry, compute_manifest_digest, encode_blob_stream,
    sha256_hex,
};

/// Path segments strictly forbidden in snapshots (excluded when untracked, refused when tracked or explicitly requested).
const FORBIDDEN_SEGMENTS: &[&str] = &[
    ".git", ".work", "target", ".direnv", ".ssh", ".gnupg", ".kube", ".docker", ".aws", ".gcloud",
    ".azure", ".secrets",
];

/// Exact filenames strictly forbidden even when tracked.
const FORBIDDEN_EXACT_FILENAMES: &[&str] = &[
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
];

/// Maximum size inspected for Git LFS pointer files.
const MAX_LFS_POINTER_BYTES: u64 = 1_024;

/// Maximum symlink chain hops before rejecting as a loop or escape.
const MAX_SYMLINK_HOPS: usize = 32;

/// Default zstd compression level for missing-blob delta uploads.
pub const DEFAULT_ZSTD_LEVEL: i32 = 3;

/// Verified clean Git submodule (gitlink) pin recorded alongside the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSubmodule {
    pub path: String,
    pub sha: String,
}

/// Complete verified source snapshot ready for manifest submission and delta blob sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceSnapshot {
    pub workspace_root: PathBuf,
    pub entries: Vec<SourceManifestEntry>,
    pub manifest_digest: String,
    pub total_bytes: u64,
    pub omitted_untracked: Vec<String>,
    pub submodules: Vec<VerifiedSubmodule>,
    /// Map from lowercase SHA-256 to relative paths holding that digest (for TOCTOU-checked delta packing).
    pub digest_to_paths: BTreeMap<String, Vec<String>>,
}

/// Discover the enclosing Git repository root from `cwd`.
pub fn find_git_workspace_root(cwd: &Path) -> Result<PathBuf> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .context("failed to invoke git rev-parse --show-toplevel")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "cannot determine Git repository root from `{}`: {}",
            cwd.display(),
            stderr.trim()
        );
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    fs::canonicalize(&root).with_context(|| format!("canonicalize Git root `{root}`"))
}

/// Build a verified [`SourceSnapshot`] for `workspace_root` with optional explicit `--include-untracked` paths.
#[allow(
    clippy::too_many_lines,
    reason = "Workspace snapshot scanning validates Git index entries, submodules, symlinks, and secret exclusions atomically."
)]
pub fn scan_workspace_snapshot(
    workspace_root: &Path,
    include_untracked: &[PathBuf],
) -> Result<SourceSnapshot> {
    let canonical_root = fs::canonicalize(workspace_root)
        .with_context(|| format!("canonicalize workspace root `{}`", workspace_root.display()))?;

    // 1. Enumerate Git index entries (`ls-files -z --stage`) to capture tracked files,
    //    staged additions/modifications/renames, and gitlinks (mode 160000).
    let (mut tracked_paths, gitlinks) = list_git_stage(&canonical_root)?;

    // 2. Verify every gitlink (submodule) recursively, record its exact clean SHA,
    //    and include its tracked source paths prefixed by the submodule path so
    //    submodule pin updates change `manifest_digest` and submodule crates exist remotely.
    let mut submodules = Vec::new();
    collect_verified_submodules_recursive(
        &canonical_root,
        "",
        gitlinks,
        &mut tracked_paths,
        &mut submodules,
    )?;
    submodules.sort_by(|a, b| a.path.cmp(&b.path));

    // 3. Enumerate non-ignored untracked files (`ls-files -z --others --exclude-standard`).
    let all_untracked = list_untracked_non_ignored(&canonical_root)?;
    let untracked_set: BTreeSet<String> = all_untracked.iter().cloned().collect();

    // 4. Resolve explicit `--include-untracked <PATH>...` selections.
    let mut selected_untracked: BTreeSet<String> = BTreeSet::new();
    for raw_inc in include_untracked {
        let norm_rel = normalize_include_path(&canonical_root, raw_inc)?;
        if let Some(reason) = forbidden_path_reason(&norm_rel, true) {
            bail!("refusing --include-untracked `{norm_rel}`: {reason}");
        }
        let abs = canonical_root.join(&norm_rel);
        let meta = fs::symlink_metadata(&abs)
            .with_context(|| format!("--include-untracked path `{norm_rel}` does not exist"))?;
        if meta.file_type().is_dir() {
            let prefix = format!("{norm_rel}/");
            let mut matched_any = false;
            for cand in &all_untracked {
                if cand.starts_with(&prefix) {
                    selected_untracked.insert(cand.clone());
                    matched_any = true;
                }
            }
            if !matched_any {
                bail!(
                    "--include-untracked directory `{norm_rel}` contains no non-ignored untracked files"
                );
            }
        } else if !meta.file_type().is_file() && !meta.file_type().is_symlink() {
            bail!("refusing special/non-regular file `{norm_rel}` in --include-untracked");
        } else {
            if !untracked_set.contains(&norm_rel) && !tracked_paths.contains(&norm_rel) {
                bail!(
                    "--include-untracked path `{norm_rel}` is gitignored (only non-ignored dev paths may be included)"
                );
            }
            selected_untracked.insert(norm_rel);
        }
    }

    // 5. Compute omitted untracked candidates (excluding standard ignored/build dirs).
    let mut omitted_untracked = Vec::new();
    for cand in &all_untracked {
        if selected_untracked.contains(cand) {
            continue;
        }
        if is_silently_excluded_untracked(cand) {
            continue;
        }
        omitted_untracked.push(cand.clone());
    }
    omitted_untracked.sort();

    // 6. Combine tracked (including verified submodule files) + explicitly included untracked paths.
    let mut candidate_paths: BTreeSet<String> = BTreeSet::new();
    for p in tracked_paths {
        candidate_paths.insert(p);
    }
    for p in selected_untracked {
        candidate_paths.insert(p);
    }

    let mut entries = Vec::with_capacity(candidate_paths.len());
    let mut digest_to_paths: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut total_bytes: u64 = 0;

    for rel in candidate_paths {
        // Plain `.envrc` is excluded from worker upload (workers enter the locked dev shell directly),
        // while `.env`, `.env.*`, `.envrc.local`, etc. are hard-refused below.
        if rel == ".envrc" || rel.ends_with("/.envrc") {
            continue;
        }

        if let Some(reason) = forbidden_path_reason(&rel, false) {
            bail!("refusing forbidden path `{rel}` in source snapshot: {reason}");
        }

        // Verify no intermediate parent directory is a symlink; if a tracked parent
        // directory was deleted in the working tree (`NotFound`), cleanly omit the leaf.
        if !verify_no_parent_symlink_or_missing(&canonical_root, &rel)? {
            continue;
        }

        let abs = canonical_root.join(&rel);
        let meta = match fs::symlink_metadata(&abs) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("stat `{rel}` during snapshot scan"));
            }
        };

        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&abs).with_context(|| format!("readlink `{rel}`"))?;
            let target_str = target
                .to_str()
                .with_context(|| format!("non-UTF-8 symlink target at `{rel}`"))?;
            validate_internal_symlink(&canonical_root, &rel, target_str)?;
            entries.push(SourceManifestEntry {
                path: rel,
                kind: SourceEntryKind::Symlink,
                executable: false,
                sha256: None,
                size: 0,
                link_target: Some(target_str.to_string()),
            });
        } else if ft.is_file() {
            let bytes = fs::read(&abs).with_context(|| format!("read `{rel}`"))?;
            let size = bytes.len() as u64;
            if is_unresolved_git_lfs_pointer(&bytes) {
                bail!(
                    "refusing unresolved Git LFS pointer at `{rel}` (hydrate LFS objects before offloading)"
                );
            }
            let sha = sha256_hex(&bytes);
            let executable = is_executable(&meta);
            total_bytes = total_bytes.saturating_add(size);
            digest_to_paths
                .entry(sha.clone())
                .or_default()
                .push(rel.clone());
            entries.push(SourceManifestEntry {
                path: rel,
                kind: SourceEntryKind::File,
                executable,
                sha256: Some(sha),
                size,
                link_target: None,
            });
        } else {
            bail!("refusing special/non-regular file `{rel}` in source snapshot");
        }
    }

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    // Validate the full symlink graph across the entire manifest to catch chained dangling symlink escapes!
    validate_manifest_symlink_graph(&entries)?;
    let manifest_digest = compute_manifest_digest(&entries)?;

    Ok(SourceSnapshot {
        workspace_root: canonical_root,
        entries,
        manifest_digest,
        total_bytes,
        omitted_untracked,
        submodules,
        digest_to_paths,
    })
}

/// Emit omitted untracked source candidates to `stderr` before staging (per §4.2).
pub fn report_omitted_untracked<W: std::io::Write>(
    snapshot: &SourceSnapshot,
    mut err: W,
) -> std::io::Result<()> {
    if snapshot.omitted_untracked.is_empty() {
        return Ok(());
    }
    writeln!(
        err,
        "harbor-rs offload: omitting {} untracked file(s) (pass --include-untracked <PATH> to include):",
        snapshot.omitted_untracked.len()
    )?;
    for path in snapshot.omitted_untracked.iter().take(20) {
        writeln!(err, "  {path}")?;
    }
    if snapshot.omitted_untracked.len() > 20 {
        writeln!(
            err,
            "  ... and {} more",
            snapshot.omitted_untracked.len() - 20
        )?;
    }
    Ok(())
}

/// Re-read and verify only the `missing_digests` requested by the broker (TOCTOU-checked)
/// and pack them into a zstd-compressed `(sha256_hex, size_u64_le, raw_bytes)` stream.
pub fn pack_missing_blobs_zstd(
    snapshot: &SourceSnapshot,
    missing_digests: &[String],
    compression_level: i32,
) -> Result<Vec<u8>> {
    let mut unique_missing: BTreeSet<&str> = BTreeSet::new();
    let mut records = Vec::new();

    for digest in missing_digests {
        if !unique_missing.insert(digest.as_str()) {
            continue;
        }
        let paths = snapshot
            .digest_to_paths
            .get(digest)
            .with_context(|| format!("broker requested unknown blob digest `{digest}`"))?;
        let rel = paths
            .first()
            .with_context(|| format!("no source path for digest `{digest}`"))?;
        let abs = snapshot.workspace_root.join(rel);
        let meta = fs::symlink_metadata(&abs)
            .with_context(|| format!("re-stat `{rel}` before delta upload"))?;
        if !meta.file_type().is_file() {
            bail!("TOCTOU violation: `{rel}` changed file type during staging");
        }
        let bytes = fs::read(&abs).with_context(|| format!("re-read `{rel}` for delta upload"))?;
        let actual = sha256_hex(&bytes);
        if actual != *digest {
            bail!(
                "TOCTOU violation: `{rel}` changed during staging (expected {digest}, actual {actual}); aborting upload"
            );
        }
        records.push(BlobRecord {
            sha256: digest.clone(),
            bytes,
        });
    }

    encode_blob_stream(&records, compression_level)
}

/// Check if a relative POSIX path violates secret/escape exclusion policy.
///
/// Returns `Some(reason)` when forbidden.
#[must_use]
pub fn forbidden_path_reason(
    rel_posix: &str,
    include_envrc_as_forbidden: bool,
) -> Option<&'static str> {
    if rel_posix.is_empty()
        || rel_posix.starts_with('/')
        || rel_posix.ends_with('/')
        || rel_posix.contains('\0')
        || rel_posix.contains('\\')
    {
        return Some("must be a normalized relative POSIX path");
    }

    let lower_full = rel_posix.to_ascii_lowercase();
    if lower_full.ends_with("attic/config.toml") {
        return Some("attic config/token file excluded from snapshot");
    }

    let segments: Vec<&str> = rel_posix.split('/').collect();
    for (idx, &seg) in segments.iter().enumerate() {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Some("contains empty, `.`, or `..` path segment");
        }
        if FORBIDDEN_SEGMENTS.contains(&seg) {
            return Some("forbidden workspace/secret directory");
        }
        let lower = seg.to_ascii_lowercase();
        // Reject top-level `secrets/` directory (e.g. `secrets/token`), while not blocking `src/secrets.rs`.
        if idx == 0 && segments.len() > 1 && lower == "secrets" {
            return Some("top-level secrets/ directory excluded from snapshot");
        }
        if idx == 0 && (seg == "result" || seg.starts_with("result-")) {
            return Some("Nix result* symlink/output excluded from snapshot");
        }
        if FORBIDDEN_EXACT_FILENAMES.contains(&lower.as_str()) {
            return Some("private key or credential file excluded from snapshot");
        }
        if lower.contains("credentials") {
            return Some("credentials file/path excluded from snapshot");
        }
        if lower == ".env"
            || lower.starts_with(".env.")
            || lower.starts_with(".env-")
            || lower.starts_with(".env_")
            || (lower.starts_with(".env") && (include_envrc_as_forbidden || lower != ".envrc"))
        {
            return Some(".env* secret/environment file excluded from snapshot");
        }
        if Path::new(&lower).extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("age")
                || ext.eq_ignore_ascii_case("pem")
                || ext.eq_ignore_ascii_case("key")
                || ext.eq_ignore_ascii_case("p12")
                || ext.eq_ignore_ascii_case("pfx")
                || ext.eq_ignore_ascii_case("kdbx")
                || ext.eq_ignore_ascii_case("jks")
        }) {
            return Some("private key, keystore, or age-encrypted secret excluded from snapshot");
        }
    }
    None
}

/// Resolve EVERY symlink across the manifest (including chained dangling symlinks such as
/// `jump -> .` + `link -> jump/../sibling`) component-by-component to prove no chain can
/// escape the workspace root, loop infinitely, or land on a forbidden secret path.
pub fn validate_manifest_symlink_graph(entries: &[SourceManifestEntry]) -> Result<()> {
    let symlinks = manifest_symlinks(entries);
    for (&link_path, &initial_target) in &symlinks {
        let resolved = resolve_virtual_symlink_chain(link_path, initial_target, &symlinks)?;
        if !resolved.is_empty()
            && let Some(reason) = forbidden_path_reason(&resolved, false)
        {
            bail!(
                "refusing symlink chain `{link_path}` resolving to forbidden path `{resolved}`: {reason}"
            );
        }
    }
    Ok(())
}

fn manifest_symlinks(entries: &[SourceManifestEntry]) -> BTreeMap<&str, &str> {
    entries
        .iter()
        .filter_map(|e| {
            if e.kind == SourceEntryKind::Symlink {
                e.link_target.as_deref().map(|t| (e.path.as_str(), t))
            } else {
                None
            }
        })
        .collect()
}

/// Bind projected input bytes to the sorted, immutable manifest, not to
/// the checkout (which may have changed since discovery).
pub(super) fn approved_digest<'a>(
    entries: &'a [SourceManifestEntry],
    path: &str,
) -> Result<Option<&'a str>> {
    let lookup = |p: &str| {
        entries
            .binary_search_by(|e| e.path.as_str().cmp(p))
            .ok()
            .map(|i| &entries[i])
    };
    let Some(entry) = lookup(path) else {
        return Ok(None);
    };
    if let Some(target) = entry.link_target.as_deref() {
        let resolved = resolve_virtual_symlink_chain(path, target, &manifest_symlinks(entries))?;
        return Ok(lookup(&resolved).and_then(|e| e.sha256.as_deref()));
    }
    Ok(entry.sha256.as_deref())
}

/// Virtually resolve `link_path -> initial_target` expanding every intermediate symlink in `symlinks`.
fn resolve_virtual_symlink_chain(
    link_path: &str,
    initial_target: &str,
    symlinks: &BTreeMap<&str, &str>,
) -> Result<String> {
    if initial_target.is_empty() || initial_target.starts_with('/') || initial_target.contains('\0')
    {
        bail!("refusing escaping or absolute symlink `{link_path}` -> `{initial_target}`");
    }

    let mut cur_dir: Vec<String> = link_path
        .rsplit_once('/')
        .map(|(p, _)| p.split('/').map(ToString::to_string).collect())
        .unwrap_or_default();
    let mut pending: Vec<String> = initial_target
        .split('/')
        .rev()
        .map(ToString::to_string)
        .collect();
    let mut hops = 0usize;

    while let Some(seg) = pending.pop() {
        match seg.as_str() {
            "" | "." => continue,
            ".." => {
                if cur_dir.pop().is_none() {
                    bail!(
                        "refusing chained symlink `{link_path}` escaping workspace root via `..`"
                    );
                }
                continue;
            }
            _ => {
                cur_dir.push(seg);
            }
        }

        let candidate = cur_dir.join("/");
        if let Some(&nested_target) = symlinks.get(candidate.as_str()) {
            hops += 1;
            if hops > MAX_SYMLINK_HOPS {
                bail!("refusing symlink loop exceeding {MAX_SYMLINK_HOPS} hops at `{link_path}`");
            }
            if nested_target.is_empty()
                || nested_target.starts_with('/')
                || nested_target.contains('\0')
            {
                bail!("refusing chained absolute symlink `{candidate}` -> `{nested_target}`");
            }
            // Pop the symlink itself back to its parent directory and push nested_target components to front.
            cur_dir.pop();
            for next_seg in nested_target.split('/').rev() {
                pending.push(next_seg.to_string());
            }
        }
    }

    Ok(cur_dir.join("/"))
}

fn is_silently_excluded_untracked(rel_posix: &str) -> bool {
    let first = rel_posix.split('/').next().unwrap_or("");
    FORBIDDEN_SEGMENTS.contains(&first)
        || first == "result"
        || first.starts_with("result-")
        || rel_posix == ".envrc"
}

fn is_unresolved_git_lfs_pointer(bytes: &[u8]) -> bool {
    if bytes.len() as u64 > MAX_LFS_POINTER_BYTES {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    text.starts_with("version https://git-lfs.github.com/spec/v1")
        && text.contains("\noid sha256:")
        && text.contains("\nsize ")
}

/// Verify no intermediate parent directory of `rel_posix` is a symlink.
/// Returns `Ok(false)` if any parent directory was deleted in the working tree (`NotFound`),
/// allowing unstaged deletion of an entire tracked directory to omit its leaves cleanly.
fn verify_no_parent_symlink_or_missing(canonical_root: &Path, rel_posix: &str) -> Result<bool> {
    let parts: Vec<&str> = rel_posix.split('/').collect();
    if parts.len() <= 1 {
        return Ok(true);
    }
    let mut cursor = canonical_root.to_path_buf();
    for seg in &parts[..parts.len() - 1] {
        cursor.push(seg);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(
                        "refusing file `{rel_posix}` traversing symlinked parent directory `{}`",
                        cursor.display()
                    );
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("stat parent directory `{}`", cursor.display()));
            }
        }
    }
    Ok(true)
}

fn validate_internal_symlink(canonical_root: &Path, rel_posix: &str, target: &str) -> Result<()> {
    if target.is_empty() || target.starts_with('/') || target.contains('\0') {
        bail!("refusing escaping or absolute symlink `{rel_posix}` -> `{target}`");
    }
    let parent_segments: Vec<&str> = rel_posix
        .rsplit_once('/')
        .map(|(p, _)| p.split('/').collect())
        .unwrap_or_default();
    let mut resolved: Vec<&str> = parent_segments;
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if resolved.pop().is_none() {
                    bail!("refusing escaping symlink `{rel_posix}` -> `{target}`");
                }
            }
            other => resolved.push(other),
        }
    }
    let resolved_rel = resolved.join("/");
    if !resolved_rel.is_empty()
        && let Some(reason) = forbidden_path_reason(&resolved_rel, false)
    {
        bail!(
            "refusing symlink `{rel_posix}` pointing to forbidden path `{resolved_rel}`: {reason}"
        );
    }
    let abs_link = canonical_root.join(rel_posix);
    if abs_link.exists() {
        let canon = fs::canonicalize(&abs_link)
            .with_context(|| format!("canonicalize symlink `{rel_posix}`"))?;
        if !canon.starts_with(canonical_root) {
            bail!(
                "refusing symlink `{rel_posix}` resolving outside workspace root to `{}`",
                canon.display()
            );
        }
    }
    Ok(())
}

type GitStageListing = (BTreeSet<String>, Vec<(String, String)>);

fn list_git_stage(workspace_root: &Path) -> Result<GitStageListing> {
    let out = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args(["ls-files", "-z", "--stage"])
        .output()
        .context("invoke `git ls-files -z --stage`")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git ls-files --stage failed: {}", stderr.trim());
    }

    let mut tracked = BTreeSet::new();
    let mut gitlinks = Vec::new();
    for rec in out.stdout.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let s = std::str::from_utf8(rec).context("non-UTF-8 path in git ls-files --stage")?;
        let Some((meta_part, path_part)) = s.split_once('\t') else {
            continue;
        };
        let mut fields = meta_part.split_whitespace();
        let mode = fields.next().unwrap_or("");
        let sha = fields.next().unwrap_or("");
        if mode == "160000" {
            gitlinks.push((path_part.to_string(), sha.to_string()));
        } else {
            tracked.insert(path_part.to_string());
        }
    }
    Ok((tracked, gitlinks))
}

fn collect_verified_submodules_recursive(
    canonical_root: &Path,
    prefix: &str,
    gitlinks: Vec<(String, String)>,
    tracked_paths: &mut BTreeSet<String>,
    submodules: &mut Vec<VerifiedSubmodule>,
) -> Result<()> {
    for (rel_sub, expected_sha) in gitlinks {
        let full_rel = if prefix.is_empty() {
            rel_sub
        } else {
            format!("{prefix}/{rel_sub}")
        };
        verify_clean_submodule(canonical_root, &full_rel, &expected_sha)?;
        submodules.push(VerifiedSubmodule {
            path: full_rel.clone(),
            sha: expected_sha,
        });
        let sub_dir = canonical_root.join(&full_rel);
        let (sub_tracked, nested_gitlinks) = list_git_stage(&sub_dir)?;
        for f in sub_tracked {
            tracked_paths.insert(format!("{full_rel}/{f}"));
        }
        if !nested_gitlinks.is_empty() {
            collect_verified_submodules_recursive(
                canonical_root,
                &full_rel,
                nested_gitlinks,
                tracked_paths,
                submodules,
            )?;
        }
    }
    Ok(())
}

fn list_untracked_non_ignored(workspace_root: &Path) -> Result<Vec<String>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(workspace_root)
        .args(["ls-files", "-z", "--others", "--exclude-standard"])
        .output()
        .context("invoke `git ls-files -z --others --exclude-standard`")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("git ls-files --others failed: {}", stderr.trim());
    }
    let mut out_paths = Vec::new();
    for rec in out.stdout.split(|&b| b == 0) {
        if rec.is_empty() {
            continue;
        }
        let s = std::str::from_utf8(rec).context("non-UTF-8 untracked path in git ls-files")?;
        out_paths.push(s.to_string());
    }
    Ok(out_paths)
}

fn verify_clean_submodule(canonical_root: &Path, rel_path: &str, expected_sha: &str) -> Result<()> {
    let sub_dir = canonical_root.join(rel_path);
    if !sub_dir.is_dir() || !sub_dir.join(".git").exists() {
        bail!(
            "unverified gitlink `{rel_path}`: submodule is uninitialized (expected commit {expected_sha})"
        );
    }

    let head_out = Command::new("git")
        .arg("-C")
        .arg(&sub_dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .with_context(|| format!("check submodule HEAD at `{rel_path}`"))?;
    if !head_out.status.success() {
        bail!("unverified gitlink `{rel_path}`: unable to resolve submodule HEAD");
    }
    let actual_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
    if actual_sha != expected_sha {
        bail!(
            "unverified gitlink `{rel_path}`: HEAD {actual_sha} != recorded index SHA {expected_sha}"
        );
    }

    let status_out = Command::new("git")
        .arg("-C")
        .arg(&sub_dir)
        .args(["status", "--porcelain=v1"])
        .output()
        .with_context(|| format!("check submodule cleanliness at `{rel_path}`"))?;
    if !status_out.status.success() || !status_out.stdout.is_empty() {
        bail!("unverified gitlink `{rel_path}`: submodule working tree is dirty");
    }
    Ok(())
}

fn normalize_include_path(canonical_root: &Path, raw: &Path) -> Result<String> {
    let joined = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        canonical_root.join(raw)
    };
    let mut normalized = PathBuf::new();
    for comp in joined.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Normal(s) => normalized.push(s),
        }
    }
    let rel = normalized.strip_prefix(canonical_root).with_context(|| {
        format!(
            "--include-untracked path `{}` escapes workspace root `{}`",
            raw.display(),
            canonical_root.display()
        )
    })?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        let Component::Normal(s) = comp else {
            bail!("invalid --include-untracked path `{}`", raw.display());
        };
        parts.push(
            s.to_str().with_context(|| {
                format!("non-UTF-8 --include-untracked path `{}`", raw.display())
            })?,
        );
    }
    if parts.is_empty() {
        bail!("--include-untracked path cannot be the workspace root itself");
    }
    Ok(parts.join("/"))
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &fs::Metadata) -> bool {
    false
}
