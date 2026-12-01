use std::process::Command;

use anyhow::Result;

use crate::{CargoCiOptions, CoverageMode, ProjectConfig, cargo_workspace_args_with, run_command};

pub fn run_coverage(cfg: &ProjectConfig, mode: CoverageMode) -> Result<()> {
    run_coverage_command(cfg, mode, coverage_command(cfg))
}

pub fn run_coverage_with(
    cfg: &ProjectConfig,
    mode: CoverageMode,
    options: CargoCiOptions,
) -> Result<()> {
    run_coverage_command(cfg, mode, coverage_command_with(cfg, options))
}

fn run_coverage_command(cfg: &ProjectConfig, mode: CoverageMode, collect: Command) -> Result<()> {
    if matches!(mode, CoverageMode::Lcov | CoverageMode::Ci { .. }) {
        std::fs::create_dir_all(cfg.workspace_root.join("target/llvm-cov"))?;
    }
    let mut command = coverage_command_for_mode(mode, collect);
    run_command(&mut command)
}

fn coverage_command_for_mode(mode: CoverageMode, mut command: Command) -> Command {
    const LCOV_ARGS: [&str; 3] = ["--lcov", "--output-path", "target/llvm-cov/lcov.info"];
    match mode {
        CoverageMode::Summary => {
            command.arg("--summary-only");
        }
        CoverageMode::Html => {
            command.arg("--html");
        }
        CoverageMode::Lcov => {
            command.args(LCOV_ARGS);
        }
        CoverageMode::Ci { fail_under_lines } => {
            command
                .args(LCOV_ARGS)
                .arg("--fail-under-lines")
                .arg(fail_under_lines.to_string());
        }
    }
    command
}

fn coverage_command(cfg: &ProjectConfig) -> Command {
    let mut command = llvm_cov_command(cfg);
    command.args(cargo_workspace_args_with(cfg, true, false));
    command
}

fn coverage_command_with(cfg: &ProjectConfig, options: CargoCiOptions) -> Command {
    let mut command = llvm_cov_command(cfg);
    command.args(cargo_workspace_args_with(
        cfg,
        options.all_features,
        options.locked,
    ));
    command
}

fn llvm_cov_command(cfg: &ProjectConfig) -> Command {
    let mut command = Command::new("cargo");
    command.current_dir(&cfg.workspace_root).arg("llvm-cov");
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(command: &Command) -> Vec<&str> {
        command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect()
    }

    #[test]
    fn workspace_selection_preserves_all_features_on_legacy_entry_point() {
        let mut cfg = ProjectConfig::from_workspace_root("/tmp/project");
        assert_eq!(
            args(&coverage_command(&cfg)),
            ["llvm-cov", "--workspace", "--all-features"]
        );
        cfg.cargo_workspace.excludes = vec!["x".into(), "y".into()];
        assert_eq!(
            args(&coverage_command(&cfg)),
            [
                "llvm-cov",
                "--workspace",
                "--exclude",
                "x",
                "--exclude",
                "y",
                "--all-features",
            ]
        );
        cfg.cargo_workspace.packages = vec!["a".into(), "b".into()];
        assert_eq!(
            args(&coverage_command(&cfg)),
            ["llvm-cov", "-p", "a", "-p", "b", "--all-features"]
        );
    }

    #[test]
    fn ci_options_override_features_and_locking() {
        let mut cfg = ProjectConfig::from_workspace_root("/tmp/project");
        assert_eq!(
            args(&coverage_command_with(&cfg, CargoCiOptions::default())),
            ["llvm-cov", "--workspace", "--all-features", "--locked"]
        );
        cfg.cargo_workspace.all_features = true;
        let options = CargoCiOptions {
            all_features: false,
            locked: false,
            ..CargoCiOptions::default()
        };
        assert_eq!(
            args(&coverage_command_with(&cfg, options)),
            ["llvm-cov", "--workspace"]
        );
    }

    #[test]
    fn modes_keep_scope_for_reports_and_ci_gate() {
        let mut cfg = ProjectConfig::from_workspace_root("/tmp/project");
        cfg.cargo_workspace.packages = vec!["a".into()];
        for (mode, suffix) in [
            (CoverageMode::Summary, &["--summary-only"][..]),
            (CoverageMode::Html, &["--html"]),
            (
                CoverageMode::Lcov,
                &["--lcov", "--output-path", "target/llvm-cov/lcov.info"],
            ),
        ] {
            let command = coverage_command_for_mode(mode, coverage_command(&cfg));
            let expected = [["llvm-cov", "-p", "a", "--all-features"].as_slice(), suffix].concat();
            assert_eq!(args(&command), expected);
        }

        let ci = coverage_command_for_mode(
            CoverageMode::Ci {
                fail_under_lines: 80,
            },
            coverage_command_with(&cfg, CargoCiOptions::default()),
        );
        assert_eq!(
            args(&ci),
            [
                "llvm-cov",
                "-p",
                "a",
                "--all-features",
                "--locked",
                "--lcov",
                "--output-path",
                "target/llvm-cov/lcov.info",
                "--fail-under-lines",
                "80",
            ]
        );
    }
}
