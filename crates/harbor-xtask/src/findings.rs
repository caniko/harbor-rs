//! Structured Rust diagnostic emission (`simit.ci-findings.v1`).
//!
//! Pure JSON interchange: `harbor-xtask` has zero Rust crate coupling to `simit`.

use std::env;
use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;

use crate::PipelineReport;

/// Schema identifier matching `simit`'s `simit.ci-findings.v1` contract.
pub const SIMIT_FINDINGS_SCHEMA: &str = "simit.ci-findings.v1";

const ZERO_REVISION: &str = "0000000000000000000000000000000000000000";

/// Run identity attached to emitted `simit.ci-findings.v1` documents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindingsIdentity {
    pub check_id: String,
    pub revision: String,
    pub run_id: String,
    pub attempt: u64,
}

impl FindingsIdentity {
    /// Inherit run identity from orchestrator env vars (`SIMIT_*`), falling back
    /// to safe local defaults when invoked standalone.
    pub fn from_env(default_check_id: &str) -> Self {
        let check_id = env::var("SIMIT_CHECK_ID")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| default_check_id.to_owned());
        let revision = env::var("SIMIT_REVISION")
            .ok()
            .filter(|v| v.len() == 40 && v.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .unwrap_or_else(|| ZERO_REVISION.to_owned());
        let run_id = env::var("SIMIT_RUN_ID")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "local".to_owned());
        let attempt = env::var("SIMIT_ATTEMPT")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(1);
        Self {
            check_id,
            revision,
            run_id,
            attempt,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct ProducerWire {
    name: String,
    version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct LocationWire {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    column: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct EvidenceWire {
    excerpt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct DiagnosisWire {
    status: &'static str,
    summary: String,
    provenance: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct SuggestedActionWire {
    kind: &'static str,
    summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FindingWire {
    check_id: String,
    fingerprint: String,
    category: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<String>,
    severity: &'static str,
    subject: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<LocationWire>,
    what_broke: String,
    raw_evidence: EvidenceWire,
    diagnosis: DiagnosisWire,
    suggested_action: SuggestedActionWire,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct FindingsDocWire {
    schema: &'static str,
    check_id: String,
    revision: String,
    run_id: String,
    attempt: u64,
    producer: ProducerWire,
    findings: Vec<FindingWire>,
}

/// Extract structured `simit.ci-findings.v1` JSON from a `PipelineReport`.
///
/// Parses `rustc` / `clippy` `--message-format=json` lines when present,
/// detects `cargo fmt --check` diffs, and emits an explicit `unknown` fallback
/// finding for any failed step that produced no structured parser matches.
pub fn render_simit_findings_json(
    report: &PipelineReport,
    identity: &FindingsIdentity,
) -> Result<String> {
    let mut findings = Vec::new();
    for step in &report.steps {
        if step.success {
            continue;
        }
        let mut step_findings = parse_rustc_json_messages(&step.stdout, &identity.check_id);
        if step_findings.is_empty() && step.label.contains("fmt") {
            let diff_files = parse_rustfmt_diff_files(&step.stdout, &step.stderr);
            if !diff_files.is_empty() {
                step_findings.push(FindingWire {
                    check_id: identity.check_id.clone(),
                    fingerprint: format!("lint/format:rustfmt:{}", diff_files.join(",")),
                    category: "lint/format".to_owned(),
                    rule: Some("rustfmt".to_owned()),
                    severity: "error",
                    subject: diff_files.join(", "),
                    location: diff_files.first().map(|p| LocationWire {
                        path: p.clone(),
                        line: None,
                        column: None,
                    }),
                    what_broke: format!(
                        "Rust formatting check failed for {} file(s): {}",
                        diff_files.len(),
                        diff_files.join(", ")
                    ),
                    raw_evidence: EvidenceWire {
                        excerpt: tail_str(&step.stdout, 1024),
                        exit_code: Some(1),
                    },
                    diagnosis: DiagnosisWire {
                        status: "confirmed",
                        summary:
                            "rustfmt --check reported formatting diffs against repository style."
                                .to_owned(),
                        provenance: diff_files
                            .iter()
                            .map(|f| format!("rustfmt-diff:{f}"))
                            .collect(),
                    },
                    suggested_action: SuggestedActionWire {
                        kind: "deterministic",
                        summary: "Reformat the listed Rust files.".to_owned(),
                        command: Some("cargo fmt --all".to_owned()),
                    },
                });
            }
        }
        if step_findings.is_empty() {
            let stdout_trimmed = step.stdout.trim();
            let stderr_trimmed = step.stderr.trim();
            let excerpt = match (stdout_trimmed.is_empty(), stderr_trimmed.is_empty()) {
                (true, true) => format!(
                    "step `{}` exited unsuccessfully with empty captured output",
                    step.label
                ),
                (false, true) => tail_str(&step.stdout, 2048),
                (true, false) => tail_str(&step.stderr, 2048),
                (false, false) => format!(
                    "[stdout]\n{}\n[stderr]\n{}",
                    tail_str(&step.stdout, 1024),
                    tail_str(&step.stderr, 1024)
                ),
            };
            step_findings.push(FindingWire {
                check_id: identity.check_id.clone(),
                fingerprint: format!(
                    "rust/harbor-ci:step-failed:{}",
                    sanitize_segment(&step.label)
                ),
                category: "rust/harbor-ci".to_owned(),
                rule: Some("step-failed".to_owned()),
                severity: "error",
                subject: step.label.clone(),
                location: None,
                what_broke: format!(
                    "`harbor-ci` step `{}` failed after {}ms.",
                    step.label, step.elapsed_ms
                ),
                raw_evidence: EvidenceWire {
                    excerpt,
                    exit_code: Some(1),
                },
                diagnosis: DiagnosisWire {
                    status: "unknown",
                    summary: format!(
                        "Step `{}` exited non-zero without structured compiler JSON diagnostics.",
                        step.label
                    ),
                    provenance: vec![format!("harbor-ci:step:{}", step.label)],
                },
                suggested_action: SuggestedActionWire {
                    kind: "investigate",
                    summary: format!(
                        "Inspect raw output of `{}` to determine the failing assertion or error.",
                        step.label
                    ),
                    command: None,
                },
            });
        }
        findings.extend(step_findings);
    }

    let doc = FindingsDocWire {
        schema: SIMIT_FINDINGS_SCHEMA,
        check_id: identity.check_id.clone(),
        revision: identity.revision.clone(),
        run_id: identity.run_id.clone(),
        attempt: identity.attempt,
        producer: ProducerWire {
            name: "harbor-ci".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        },
        findings,
    };
    let mut json =
        serde_json::to_string_pretty(&doc).context("serializing simit.ci-findings.v1")?;
    json.push('\n');
    Ok(json)
}

/// Atomically write `simit.ci-findings.v1` JSON for a completed pipeline run.
pub fn write_simit_findings(
    path: impl AsRef<Path>,
    report: &PipelineReport,
    identity: &FindingsIdentity,
) -> Result<()> {
    let path = path.as_ref();
    let json = render_simit_findings_json(report, identity)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(json.as_bytes())?;
    temp.persist(path)
        .map_err(|err| err.error)
        .with_context(|| format!("atomically writing findings {}", path.display()))?;
    Ok(())
}

fn parse_rustc_json_messages(stdout: &str, check_id: &str) -> Vec<FindingWire> {
    let mut out = Vec::new();
    for line in stdout.lines().filter(|l| l.starts_with('{')) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if value.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let Some(msg) = value.get("message") else {
            continue;
        };
        let level = msg.get("level").and_then(Value::as_str).unwrap_or("");
        if level != "error" {
            continue;
        }
        let text = msg
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if text.is_empty()
            || text.starts_with("aborting due to")
            || text.starts_with("could not compile")
        {
            continue;
        }
        let code = msg
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let category = if code.as_deref().is_some_and(|c| c.starts_with("clippy::")) {
            "lint/clippy"
        } else {
            "compile/rustc"
        };
        let primary_span = msg
            .get("spans")
            .and_then(Value::as_array)
            .and_then(|spans| {
                spans
                    .iter()
                    .find(|s| s.get("is_primary").and_then(Value::as_bool) == Some(true))
                    .or_else(|| spans.first())
            });
        let location = primary_span.and_then(|span| {
            let file = span.get("file_name").and_then(Value::as_str)?;
            Some(LocationWire {
                path: file.to_owned(),
                line: span
                    .get("line_start")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok()),
                column: span
                    .get("column_start")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok()),
            })
        });
        let target_name = value
            .get("target")
            .and_then(|t| t.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("workspace");
        let code_key = code.as_deref().unwrap_or("error");
        let loc_key = location.as_ref().map_or_else(
            || target_name.to_owned(),
            |l| format!("{}:{}", l.path, l.line.unwrap_or(0)),
        );
        let machine_fix = find_machine_applicable_suggestion(msg);
        let (action_kind, action_summary) = if let Some(fix) = machine_fix {
            ("deterministic", format!("Apply compiler suggestion: {fix}"))
        } else {
            (
                "heuristic",
                format!("Fix `{code_key}` in `{loc_key}`: {text}"),
            )
        };
        let rendered = msg.get("rendered").and_then(Value::as_str).unwrap_or(text);
        let mut provenance = vec![format!("rustc-json:{code_key}:{loc_key}")];
        if let Some(loc) = &location
            && let Some(col) = loc.column
        {
            provenance[0] = format!(
                "rustc-json:{code_key}:{}:{}:{col}",
                loc.path,
                loc.line.unwrap_or(0)
            );
        }
        let fingerprint = format!("{category}:{code_key}:{loc_key}");
        let what_broke = format!("{code_key} at `{loc_key}`: {text}");
        out.push(FindingWire {
            check_id: check_id.to_owned(),
            fingerprint,
            category: category.to_owned(),
            rule: code,
            severity: "error",
            subject: target_name.to_owned(),
            location,
            what_broke,
            raw_evidence: EvidenceWire {
                excerpt: tail_str(rendered, 1024),
                exit_code: Some(101),
            },
            diagnosis: DiagnosisWire {
                status: "confirmed",
                summary: text.to_owned(),
                provenance,
            },
            suggested_action: SuggestedActionWire {
                kind: action_kind,
                summary: action_summary,
                command: None,
            },
        });
    }
    out
}

fn find_machine_applicable_suggestion(msg: &Value) -> Option<String> {
    let children = msg.get("children").and_then(Value::as_array)?;
    for child in children {
        if let Some(spans) = child.get("spans").and_then(Value::as_array) {
            for span in spans {
                if span.get("suggestion_applicability").and_then(Value::as_str)
                    == Some("MachineApplicable")
                    && let Some(replacement) =
                        span.get("suggested_replacement").and_then(Value::as_str)
                {
                    let help = child
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("replace");
                    return Some(format!("{help}: `{}`", replacement.trim()));
                }
            }
        }
    }
    None
}

fn parse_rustfmt_diff_files(stdout: &str, stderr: &str) -> Vec<String> {
    let mut files = Vec::new();
    for line in stdout.lines().chain(stderr.lines()) {
        if let Some(rest) = line.strip_prefix("Diff in ") {
            let trimmed = rest
                .split(" at line ")
                .next()
                .unwrap_or(rest)
                .trim_end_matches(':')
                .trim();
            // Newer rustfmt prints `Diff in /path/to/file.rs:12:` — strip trailing `:<line>`.
            let path = match trimmed.rsplit_once(':') {
                Some((head, tail))
                    if !head.is_empty()
                        && !tail.is_empty()
                        && tail.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    head
                }
                _ => trimmed,
            };
            if !path.is_empty() && !files.iter().any(|existing| existing == path) {
                files.push(path.to_owned());
            }
        }
    }
    files
}

fn sanitize_segment(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

fn tail_str(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.trim().to_owned();
    }
    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) && start < text.len() {
        start += 1;
    }
    text[start..].trim().to_owned()
}
