use std::fs;
use std::path::PathBuf;

use harbor_xtask::{
    CargoCiOptions, CargoWorkspace, CheckProfile, CommandSpec, FindingsIdentity, PipelinePlan,
    ProjectConfig, SIMIT_FINDINGS_SCHEMA, TestRunner, cargo_ci_plan_with_nextest_args,
    render_simit_findings_json, write_simit_findings,
};
use serde_json::Value;
use tempfile::tempdir;

fn project() -> ProjectConfig {
    ProjectConfig {
        workspace_root: PathBuf::from("/tmp/project"),
        cargo_workspace: CargoWorkspace {
            packages: Vec::new(),
            excludes: Vec::new(),
            all_features: true,
        },
        spec_file: None,
        copr: None,
        docs: Vec::new(),
        nix_packages: Vec::new(),
    }
}

#[test]
fn no_fail_fast_and_json_diagnostics_update_plan_args() {
    let plan = cargo_ci_plan_with_nextest_args(
        &project(),
        CheckProfile::Default,
        CargoCiOptions {
            test_runner: TestRunner::Nextest,
            no_fail_fast: true,
            json_diagnostics: true,
            ..CargoCiOptions::default()
        },
        &["--profile".to_owned(), "ci".to_owned()],
    );
    assert!(
        plan.steps()[1]
            .args
            .contains(&"--message-format=json-render-diagnostics".to_owned())
    );
    assert!(plan.steps()[2].args.contains(&"--no-fail-fast".to_owned()));
    assert!(
        plan.steps()[3]
            .args
            .contains(&"--message-format=json-render-diagnostics".to_owned())
    );

    // Explicit caller `--fail-fast` is respected.
    let explicit_fail_fast = cargo_ci_plan_with_nextest_args(
        &project(),
        CheckProfile::Fast,
        CargoCiOptions {
            test_runner: TestRunner::Nextest,
            no_fail_fast: true,
            ..CargoCiOptions::default()
        },
        &["--fail-fast".to_owned()],
    );
    assert!(
        !explicit_fail_fast.steps()[2]
            .args
            .contains(&"--no-fail-fast".to_owned())
    );
}

#[test]
fn emits_structured_findings_for_rustc_json_rustfmt_and_unknown_fallback() {
    let rustc_line = serde_json::json!({
        "reason": "compiler-message",
        "target": { "name": "demo_crate" },
        "message": {
            "level": "error",
            "message": "mismatched types",
            "code": { "code": "E0308" },
            "spans": [
                {
                    "file_name": "src/lib.rs",
                    "line_start": 12,
                    "column_start": 5,
                    "is_primary": true
                }
            ],
            "children": [
                {
                    "message": "try converting the expression",
                    "spans": [
                        {
                            "suggestion_applicability": "MachineApplicable",
                            "suggested_replacement": "value.to_string()"
                        }
                    ]
                }
            ],
            "rendered": "error[E0308]: mismatched types"
        }
    })
    .to_string();

    let clippy_line = serde_json::json!({
        "reason": "compiler-message",
        "target": { "name": "demo_crate" },
        "message": {
            "level": "error",
            "message": "redundant clone",
            "code": { "code": "clippy::redundant_clone" },
            "spans": [
                {
                    "file_name": "src/main.rs",
                    "line_start": 27,
                    "column_start": 9,
                    "is_primary": true
                }
            ],
            "children": [],
            "rendered": "error: redundant clone"
        }
    })
    .to_string();

    let clippy_script = format!("printf '%s\\n%s\\n' '{rustc_line}' '{clippy_line}'; exit 101");
    let (report, error) = PipelinePlan::new()
        .step(
            CommandSpec::new("cargo fmt", "sh")
                .args(["-c", "echo 'Diff in src/lib.rs at line 3:'; exit 1"])
                .capture(),
        )
        .step(
            CommandSpec::new("cargo clippy", "sh")
                .args(["-c", &clippy_script])
                .capture(),
        )
        .step(
            CommandSpec::new("cargo test", "sh")
                .args(["-c", "echo 'test auth::smoke ... FAILED' >&2; exit 101"])
                .capture(),
        )
        .keep_going(true)
        .run_with_report();
    assert!(error.is_some());

    let identity = FindingsIdentity {
        check_id: "rust/ci".to_owned(),
        revision: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        run_id: "run-42".to_owned(),
        attempt: 1,
    };
    let json = render_simit_findings_json(&report, &identity).expect("render findings");
    let parsed: Value = serde_json::from_str(&json).expect("valid json");
    assert_eq!(parsed["schema"], SIMIT_FINDINGS_SCHEMA);
    assert_eq!(parsed["check_id"], "rust/ci");
    let findings = parsed["findings"].as_array().expect("findings array");
    assert_eq!(findings.len(), 4);

    // 1. rustfmt diff -> confirmed + deterministic
    assert_eq!(findings[0]["category"], "lint/format");
    assert_eq!(findings[0]["diagnosis"]["status"], "confirmed");
    assert_eq!(findings[0]["suggested_action"]["kind"], "deterministic");

    // 2. rustc E0308 with MachineApplicable -> confirmed + deterministic
    assert_eq!(findings[1]["category"], "compile/rustc");
    assert_eq!(findings[1]["rule"], "E0308");
    assert_eq!(findings[1]["diagnosis"]["status"], "confirmed");
    assert_eq!(findings[1]["suggested_action"]["kind"], "deterministic");

    // 3. clippy lint without MachineApplicable -> confirmed + heuristic
    assert_eq!(findings[2]["category"], "lint/clippy");
    assert_eq!(findings[2]["rule"], "clippy::redundant_clone");
    assert_eq!(findings[2]["diagnosis"]["status"], "confirmed");
    assert_eq!(findings[2]["suggested_action"]["kind"], "heuristic");

    // 4. cargo test plain text -> unknown + investigate
    assert_eq!(findings[3]["category"], "rust/harbor-ci");
    assert_eq!(findings[3]["diagnosis"]["status"], "unknown");
    assert_eq!(findings[3]["suggested_action"]["kind"], "investigate");

    // Atomic file write round-trip.
    let tmp = tempdir().expect("tempdir");
    let out = tmp.path().join("nested").join("findings.json");
    write_simit_findings(&out, &report, &identity).expect("write findings");
    let on_disk = fs::read_to_string(&out).expect("read findings");
    assert_eq!(on_disk, json);
}
