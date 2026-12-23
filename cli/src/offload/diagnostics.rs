//! Structured Rust JSON diagnostic path rewriting and terminal binding guards (§4.2).

use std::path::Path;

use anyhow::{Result, bail};
use serde_json::Value;

use crate::offload::wire::{EventRecord, EventStreamKind, OffloadOperation, TerminalResult};

/// Known Cargo / rustc JSON path keys whose string values (or arrays of strings)
/// represent filesystem paths eligible for `/workspace/<repo>` prefix rewriting.
///
/// Source excerpts (`spans[].text[].text`), `suggested_replacement`, `label`, and
/// arbitrary diagnostic messages are explicitly EXCLUDED so span byte/column
/// offsets and source literals remain untouched.
const REWRITABLE_PATH_KEYS: &[&str] = &[
    "file_name",
    "manifest_path",
    "src_path",
    "package_id",
    "executable",
    "filenames",
    "out_dir",
    "workspace_root",
    "target_directory",
];

/// Rewrite `/workspace/<repo>` prefixes inside known path fields of a structured
/// Rust/Cargo JSON diagnostic back to `local_root` without altering JSON structure,
/// source-code text excerpts, suggested replacements, spans, or non-matching prefixes.
#[must_use]
pub fn rewrite_json_diagnostic(value: &Value, remote_prefix: &str, local_root: &Path) -> Value {
    let remote = remote_prefix.trim_end_matches('/');
    let local = local_root.to_string_lossy();
    let local_clean = local.trim_end_matches('/');
    rewrite_value(value, None, remote, local_clean)
}

/// Rewrite a single stdout/stderr text line: if the line parses as a JSON object,
/// rewrite only structured path fields so JSON quoting, source text, and spans remain
/// intact; otherwise rewrite boundary-delimited occurrences of `remote_prefix`.
#[must_use]
pub fn rewrite_stream_line(line: &str, remote_prefix: &str, local_root: &Path) -> String {
    let trimmed = line.trim();
    if trimmed.starts_with('{')
        && trimmed.ends_with('}')
        && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
    {
        let rewritten = rewrite_json_diagnostic(&parsed, remote_prefix, local_root);
        if let Ok(serialized) = serde_json::to_string(&rewritten) {
            return serialized;
        }
    }
    let remote = remote_prefix.trim_end_matches('/');
    let local = local_root.to_string_lossy();
    let local_clean = local.trim_end_matches('/');
    rewrite_plain_text(line, remote, local_clean)
}

/// Enforce the §4.2 zero-artifact-bytes invariant for `check`, `clippy`, and `nextest`.
pub fn validate_event_for_operation(op: OffloadOperation, event: &EventRecord) -> Result<()> {
    if op.forbids_artifacts() && event.stream == EventStreamKind::Artifact {
        bail!(
            "protocol violation: remote `{}` emitted unexpected artifact event (seq={})",
            op.as_str(),
            event.seq
        );
    }
    Ok(())
}

/// Enforce source-manifest binding, pod-UID binding, and zero-artifact-bytes
/// invariants on EVERY terminal result (including `check`, `clippy`, `nextest`,
/// and non-fetch `build`).
pub fn validate_terminal_for_operation(
    op: OffloadOperation,
    terminal: &TerminalResult,
    expected_manifest_digest: &str,
    expected_pod_uid: Option<&str>,
) -> Result<()> {
    if terminal.manifest_digest != expected_manifest_digest {
        bail!(
            "terminal verdict manifestDigest mismatch for `{}`: expected `{expected_manifest_digest}`, got `{}`",
            op.as_str(),
            terminal.manifest_digest
        );
    }
    if let Some(expected_uid) = expected_pod_uid
        && !expected_uid.is_empty()
        && terminal.pod_uid != expected_uid
    {
        bail!(
            "terminal verdict podUid mismatch for `{}`: expected `{expected_uid}`, got `{}`",
            op.as_str(),
            terminal.pod_uid
        );
    }
    if op.forbids_artifacts() && !terminal.artifacts.is_empty() {
        bail!(
            "protocol violation: remote `{}` returned {} artifact(s), expected zero",
            op.as_str(),
            terminal.artifacts.len()
        );
    }
    Ok(())
}

fn rewrite_value(val: &Value, parent_key: Option<&str>, remote: &str, local: &str) -> Value {
    match val {
        Value::String(s) => {
            if parent_key == Some("rendered") {
                Value::String(rewrite_plain_text(s, remote, local))
            } else if parent_key.is_some_and(|k| REWRITABLE_PATH_KEYS.contains(&k)) {
                Value::String(rewrite_string_field(s, remote, local))
            } else {
                Value::String(s.clone())
            }
        }
        Value::Array(items) => {
            // Propagate `parent_key` for string arrays like `filenames: ["/workspace/..."]`,
            // while nested object arrays (`spans`, `text`, `children`) resolve per inner key.
            Value::Array(
                items
                    .iter()
                    .map(|item| rewrite_value(item, parent_key, remote, local))
                    .collect(),
            )
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let next_v = rewrite_value(v, Some(k.as_str()), remote, local);
                out.insert(k.clone(), next_v);
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn rewrite_string_field(s: &str, remote: &str, local: &str) -> String {
    if remote.is_empty() {
        return s.to_string();
    }
    if s == remote {
        return local.to_string();
    }
    if let Some(rest) = s.strip_prefix(remote)
        && rest.starts_with('/')
    {
        return format!("{local}{rest}");
    }
    if s.contains(remote) {
        return rewrite_plain_text(s, remote, local);
    }
    s.to_string()
}

/// Replace `remote` only at path boundaries (never matching `/workspace/repo-other`).
fn rewrite_plain_text(text: &str, remote: &str, local: &str) -> String {
    if remote.is_empty() || !text.contains(remote) {
        return text.to_string();
    }
    let bytes = text.as_bytes();
    let rlen = remote.len();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;

    while let Some(rel_idx) = text[cursor..].find(remote) {
        let start = cursor + rel_idx;
        let end = start + rlen;

        let left_ok = start == 0
            || matches!(
                bytes[start - 1],
                b' ' | b'\t'
                    | b'\n'
                    | b'\r'
                    | b':'
                    | b'('
                    | b'['
                    | b'"'
                    | b'\''
                    | b'='
                    | b'`'
                    | b'/'
            );
        let right_ok = end == bytes.len()
            || matches!(
                bytes[end],
                b'/' | b':'
                    | b' '
                    | b'\t'
                    | b'\n'
                    | b'\r'
                    | b')'
                    | b']'
                    | b'"'
                    | b'\''
                    | b','
                    | b'#'
                    | b'`'
            );

        if left_ok && right_ok {
            out.push_str(&text[cursor..start]);
            out.push_str(local);
        } else {
            out.push_str(&text[cursor..end]);
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}
