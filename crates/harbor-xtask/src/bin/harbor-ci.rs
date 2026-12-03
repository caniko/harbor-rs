use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use harbor_xtask::{
    CargoWorkspace, CheckProfile, FindingsIdentity, ProjectConfig, cargo_ci_plan_with_nextest_args,
    load_harbor_ci_config, write_report, write_simit_findings,
};

fn main() -> Result<()> {
    let mut profile = CheckProfile::Default;
    let mut keep_going = false;
    let mut no_fail_fast = false;
    let mut report_path = None;
    let mut findings_out = env::var_os("SIMIT_FINDINGS_OUT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let mut check_id_override = None;
    let mut jobs_override: Option<u32> = None;
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "fast" => profile = CheckProfile::Fast,
            "default" => profile = CheckProfile::Default,
            "full" => profile = CheckProfile::Full,
            "--keep-going" => {
                keep_going = true;
                no_fail_fast = true;
            }
            "--no-fail-fast" => no_fail_fast = true,
            "--report" => {
                report_path = Some(PathBuf::from(
                    args.next().context("--report requires a path")?,
                ));
            }
            "--findings-out" => {
                findings_out = Some(PathBuf::from(
                    args.next().context("--findings-out requires a path")?,
                ));
            }
            "--check-id" => {
                check_id_override = Some(args.next().context("--check-id requires a value")?);
            }
            "--jobs" | "-j" => {
                let raw = args.next().context("--jobs requires a positive integer")?;
                let parsed: u32 = raw
                    .parse()
                    .with_context(|| format!("invalid --jobs value `{raw}`"))?;
                if parsed == 0 {
                    bail!("--jobs must be >= 1");
                }
                jobs_override = Some(parsed);
            }
            "--help" | "-h" => {
                println!(
                    "Usage: harbor-ci [fast|default|full] [--keep-going] [--no-fail-fast] [--jobs N] [--report PATH] [--findings-out PATH] [--check-id ID]"
                );
                return Ok(());
            }
            other => bail!("unknown harbor-ci argument `{other}`; use --help"),
        }
    }

    let root = env::current_dir().context("reading current directory")?;
    let config = load_harbor_ci_config(&root)?;
    let mut project = ProjectConfig::from_workspace_root(&root);
    project.cargo_workspace = CargoWorkspace {
        packages: config.packages.clone(),
        excludes: config.excludes.clone(),
        all_features: config.all_features,
    };

    let mut cargo_options = config.cargo_options();
    cargo_options.no_fail_fast = no_fail_fast;
    cargo_options.json_diagnostics = findings_out.is_some();

    let mut plan =
        cargo_ci_plan_with_nextest_args(&project, profile, cargo_options, &config.nextest_args)
            .keep_going(keep_going);

    if findings_out.is_some() {
        plan = plan.capture_all(true);
    }

    // Inherit outer orchestrator concurrency budget without multiplying parallelism.
    let parse_positive_env = |key: &str| {
        env::var(key)
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&n| n >= 1)
    };
    let build_jobs = jobs_override.or_else(|| {
        if env::var_os("CARGO_BUILD_JOBS").is_some() {
            None
        } else {
            parse_positive_env("SIMIT_MAX_JOBS")
        }
    });
    if let Some(jobs) = build_jobs {
        plan = plan.env_all("CARGO_BUILD_JOBS", jobs.to_string());
    }
    let test_threads = jobs_override
        .or_else(|| parse_positive_env("CARGO_BUILD_JOBS"))
        .or_else(|| parse_positive_env("SIMIT_MAX_JOBS"));
    if let Some(threads) = test_threads {
        let threads_str = threads.to_string();
        if env::var_os("NEXTEST_TEST_THREADS").is_none() {
            plan = plan.env_all("NEXTEST_TEST_THREADS", &threads_str);
        }
        if env::var_os("RUST_TEST_THREADS").is_none() {
            plan = plan.env_all("RUST_TEST_THREADS", &threads_str);
        }
    }

    // Write reports before failing: a failed run is when they matter most.
    let (report, error) = plan.run_with_report();
    if findings_out.is_some() {
        for step in &report.steps {
            if !step.success && !step.stderr.trim().is_empty() {
                eprintln!("=== {} stderr ===\n{}", step.label, step.stderr.trim_end());
            }
        }
    }
    if let Some(path) = report_path {
        write_report(path, &report)?;
    }
    if let Some(path) = findings_out {
        let mut identity = FindingsIdentity::from_env("rust/harbor-ci");
        if let Some(check_id) = check_id_override {
            identity.check_id = check_id;
        }
        write_simit_findings(path, &report, &identity)?;
    }
    error.map_or(Ok(()), Err)
}
