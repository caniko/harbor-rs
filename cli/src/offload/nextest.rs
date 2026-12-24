//! Zero-boilerplate host-affinity nextest partitioning, policy table, and reconciliation (§4.2).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use toml_edit::{ImDocument, Item};

use super::cargo_config::read_regular_file_bounded;
use super::policy::AuthorizedInvocation;
use super::snapshot::SourceSnapshot;
use super::wire::sha256_hex;

/// Current schema version of the central Harbor host-affinity policy.
pub const HOST_AFFINITY_POLICY_VERSION: u32 = 1;

/// Unique test case identity within a Cargo workspace nextest listing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestId {
    pub binary_id: String,
    pub test_name: String,
}

impl TestId {
    fn push_filter(&self, out: &mut String) {
        out.push_str("binary_id(=");
        push_matcher_value(out, &self.binary_id);
        out.push_str(") & test(=");
        push_matcher_value(out, &self.test_name);
        out.push(')');
    }
}

// Nextest equality matchers use filterset escapes, not shell or regex quoting.
fn push_matcher_value(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '\\' | ')' | ',' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\u{0}"),
            _ => out.push(ch),
        }
    }
}

/// Execution affinity classification for one test case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TestAffinity {
    /// Approved pure portable test eligible for remote worker execution.
    RemotePortable,
    /// Must execute locally on the workstation (or inside a `kvm`-qualified VM check, not Cargo nextest).
    HostLocal,
}

/// Host-local hardware/desktop/service fixture categories enforced by the hard local deny set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LocalFixtureKind {
    Dbus,
    KeyringOo7,
    Fido2Nitrokey,
    WaylandX11Vulkan,
    AdbUsb,
    SysfsHwmon,
    SystemdUser,
    CgroupsPsi,
    LocalPostgres,
    LocalClickHouse,
}

impl LocalFixtureKind {
    /// Human-readable fixture description.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dbus => "dbus",
            Self::KeyringOo7 => "oo7-keyring",
            Self::Fido2Nitrokey => "fido2-nitrokey",
            Self::WaylandX11Vulkan => "wayland-x11-vulkan",
            Self::AdbUsb => "adb-usb",
            Self::SysfsHwmon => "sysfs-hwmon",
            Self::SystemdUser => "systemd-user",
            Self::CgroupsPsi => "cgroups-psi",
            Self::LocalPostgres => "local-postgres",
            Self::LocalClickHouse => "local-clickhouse",
        }
    }
}

/// Rule in the central versioned host-affinity policy keyed by `(repo_id, binary_id, test_id_pattern)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AffinityRule {
    pub repo_id: String,
    pub binary_id: String,
    pub test_id_pattern: String,
    pub affinity: TestAffinity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_fixture: Option<LocalFixtureKind>,
    pub reason: String,
}

/// Hard local deny pattern that ALWAYS keeps matching tests `host-local` for Cargo nextest,
/// even when a broader suite rule marks a binary as portable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardLocalDenyRule {
    pub needle: String,
    pub fixture: LocalFixtureKind,
    pub reason: String,
}

/// Embedded versioned central Harbor host-affinity policy (§4.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostAffinityPolicy {
    pub version: u32,
    pub hard_local_denies: Vec<HardLocalDenyRule>,
    pub rules: Vec<AffinityRule>,
}

impl HostAffinityPolicy {
    /// Return the embedded v1 central host-affinity policy with host-qualified `repo_id`s
    /// (preventing cross-origin consent/policy aliasing).
    #[allow(
        clippy::too_many_lines,
        reason = "Embedded v1 host-affinity policy enumerates every reviewed hard-local deny rule in one table."
    )]
    #[must_use]
    pub fn embedded_v1() -> Self {
        let hard_local_denies = vec![
            HardLocalDenyRule {
                needle: "dbus".to_string(),
                fixture: LocalFixtureKind::Dbus,
                reason: "requires host D-Bus session/system bus".to_string(),
            },
            HardLocalDenyRule {
                needle: "zbus".to_string(),
                fixture: LocalFixtureKind::Dbus,
                reason: "requires host D-Bus session/system bus".to_string(),
            },
            HardLocalDenyRule {
                needle: "oo7".to_string(),
                fixture: LocalFixtureKind::KeyringOo7,
                reason: "requires host oo7 secret-service keyring".to_string(),
            },
            HardLocalDenyRule {
                needle: "keyring".to_string(),
                fixture: LocalFixtureKind::KeyringOo7,
                reason: "requires host keyring service".to_string(),
            },
            HardLocalDenyRule {
                needle: "secret_service".to_string(),
                fixture: LocalFixtureKind::KeyringOo7,
                reason: "requires host secret-service keyring".to_string(),
            },
            HardLocalDenyRule {
                needle: "fido2".to_string(),
                fixture: LocalFixtureKind::Fido2Nitrokey,
                reason: "requires host FIDO2 hardware token".to_string(),
            },
            HardLocalDenyRule {
                needle: "nitrokey".to_string(),
                fixture: LocalFixtureKind::Fido2Nitrokey,
                reason: "requires host Nitrokey hardware token".to_string(),
            },
            HardLocalDenyRule {
                needle: "yubikey".to_string(),
                fixture: LocalFixtureKind::Fido2Nitrokey,
                reason: "requires host FIDO2 hardware token".to_string(),
            },
            HardLocalDenyRule {
                needle: "wayland".to_string(),
                fixture: LocalFixtureKind::WaylandX11Vulkan,
                reason: "requires host Wayland display".to_string(),
            },
            HardLocalDenyRule {
                needle: "x11".to_string(),
                fixture: LocalFixtureKind::WaylandX11Vulkan,
                reason: "requires host X11 display".to_string(),
            },
            HardLocalDenyRule {
                needle: "vulkan".to_string(),
                fixture: LocalFixtureKind::WaylandX11Vulkan,
                reason: "requires host Vulkan GPU device".to_string(),
            },
            HardLocalDenyRule {
                needle: "adb".to_string(),
                fixture: LocalFixtureKind::AdbUsb,
                reason: "requires host ADB/USB device".to_string(),
            },
            HardLocalDenyRule {
                needle: "usb_".to_string(),
                fixture: LocalFixtureKind::AdbUsb,
                reason: "requires host USB device".to_string(),
            },
            HardLocalDenyRule {
                needle: "libusb".to_string(),
                fixture: LocalFixtureKind::AdbUsb,
                reason: "requires host USB device".to_string(),
            },
            HardLocalDenyRule {
                needle: "hwmon".to_string(),
                fixture: LocalFixtureKind::SysfsHwmon,
                reason: "requires host /sys/class/hwmon sensors".to_string(),
            },
            HardLocalDenyRule {
                needle: "systemd_user".to_string(),
                fixture: LocalFixtureKind::SystemdUser,
                reason: "requires host systemd --user bus".to_string(),
            },
            HardLocalDenyRule {
                needle: "systemctl_user".to_string(),
                fixture: LocalFixtureKind::SystemdUser,
                reason: "requires host systemd --user bus".to_string(),
            },
            HardLocalDenyRule {
                needle: "cgroup".to_string(),
                fixture: LocalFixtureKind::CgroupsPsi,
                reason: "requires host cgroups v2 hierarchy".to_string(),
            },
            HardLocalDenyRule {
                needle: "psi_pressure".to_string(),
                fixture: LocalFixtureKind::CgroupsPsi,
                reason: "requires host /proc/pressure PSI interface".to_string(),
            },
            HardLocalDenyRule {
                needle: "postgres".to_string(),
                fixture: LocalFixtureKind::LocalPostgres,
                reason: "requires local Postgres fixture".to_string(),
            },
            HardLocalDenyRule {
                needle: "clickhouse".to_string(),
                fixture: LocalFixtureKind::LocalClickHouse,
                reason: "requires local ClickHouse fixture".to_string(),
            },
        ];

        // Reviewed pure suites for Phase 1 pilots + explicit host-local Archetype 4 guards,
        // keyed by host-qualified repository IDs so unrelated forge origins never alias.
        let rules = vec![
            AffinityRule {
                repo_id: "github.com/caniko/media-oxide".to_string(),
                binary_id: "*".to_string(),
                test_id_pattern: "*".to_string(),
                affinity: TestAffinity::RemotePortable,
                required_fixture: None,
                reason: "Phase 1 approved pure CPU pilot suite".to_string(),
            },
            AffinityRule {
                repo_id: "github.com/caniko/queryfabric".to_string(),
                binary_id: "*".to_string(),
                test_id_pattern: "*".to_string(),
                affinity: TestAffinity::RemotePortable,
                required_fixture: None,
                reason: "Phase 1 approved pure CPU pilot suite".to_string(),
            },
            AffinityRule {
                repo_id: "github.com/caniko/android-manager".to_string(),
                binary_id: "*".to_string(),
                test_id_pattern: "*".to_string(),
                affinity: TestAffinity::HostLocal,
                required_fixture: Some(LocalFixtureKind::AdbUsb),
                reason: "host ADB/USB desktop-coupled repository".to_string(),
            },
            AffinityRule {
                repo_id: "github.com/caniko/nix-oo7-desktop".to_string(),
                binary_id: "*".to_string(),
                test_id_pattern: "*".to_string(),
                affinity: TestAffinity::HostLocal,
                required_fixture: Some(LocalFixtureKind::KeyringOo7),
                reason: "host oo7 keyring / D-Bus desktop repository".to_string(),
            },
            AffinityRule {
                repo_id: "github.com/caniko/secret-manager".to_string(),
                binary_id: "*".to_string(),
                test_id_pattern: "*".to_string(),
                affinity: TestAffinity::HostLocal,
                required_fixture: Some(LocalFixtureKind::Fido2Nitrokey),
                reason: "host FIDO2/Nitrokey secret repository".to_string(),
            },
            AffinityRule {
                repo_id: "github.com/caniko/cosmic-obs".to_string(),
                binary_id: "*".to_string(),
                test_id_pattern: "*".to_string(),
                affinity: TestAffinity::HostLocal,
                required_fixture: Some(LocalFixtureKind::WaylandX11Vulkan),
                reason: "host Wayland/desktop compositor repository".to_string(),
            },
            AffinityRule {
                repo_id: "github.com/caniko/sc".to_string(),
                binary_id: "*".to_string(),
                test_id_pattern: "*".to_string(),
                affinity: TestAffinity::HostLocal,
                required_fixture: Some(LocalFixtureKind::SysfsHwmon),
                reason: "host /sys/class/hwmon sensor control repository".to_string(),
            },
        ];

        Self {
            version: HOST_AFFINITY_POLICY_VERSION,
            hard_local_denies,
            rules,
        }
    }

    /// Returns `true` ONLY when `repo_id` has at least one approved `RemotePortable` rule
    /// (preventing wholly host-local or unclassified repositories from uploading source or
    /// starting remote nextest jobs).
    #[must_use]
    pub fn repo_has_remote_portable_rules(&self, repo_id: &str) -> bool {
        let mut has_portable = false;
        let mut blanket_host_local = false;
        for rule in &self.rules {
            if !glob_match(&rule.repo_id, repo_id) {
                continue;
            }
            match rule.affinity {
                TestAffinity::RemotePortable => has_portable = true,
                TestAffinity::HostLocal if rule.binary_id == "*" && rule.test_id_pattern == "*" => {
                    blanket_host_local = true;
                }
                TestAffinity::HostLocal => {}
            }
        }
        has_portable && !blanket_host_local
    }

    /// Build a nextest `-E` filter expression that excludes EVERY hard local deny needle
    /// across both `test(...)` and `binary_id(...)` so remote workers can NEVER execute
    /// host-local tests even before full per-test selector partitioning.
    #[must_use]
    pub fn hard_local_deny_filter_expr(&self) -> String {
        let joined: Vec<&str> = self
            .hard_local_denies
            .iter()
            .map(|d| d.needle.as_str())
            .collect();
        let regex_body = joined.join("|");
        format!("not (test(/(?i){regex_body}/) | binary_id(/(?i){regex_body}/))")
    }

    /// Classify one `(repo_id, binary_id, test_name)` under this policy.
    ///
    /// Invariants (§4.2):
    /// 1. The hard local deny set ALWAYS wins for Cargo nextest.
    /// 2. Most-specific matching rule (`exact > prefix/glob > wildcard`) wins outside the deny set.
    /// 3. Unknown or unclassified suites stay strictly `HostLocal`.
    #[must_use]
    pub fn classify(&self, repo_id: &str, binary_id: &str, test_name: &str) -> TestClassification {
        let lower_bin = binary_id.to_ascii_lowercase();
        let lower_test = test_name.to_ascii_lowercase();
        for deny in &self.hard_local_denies {
            let needle = deny.needle.to_ascii_lowercase();
            if lower_test.contains(&needle) || lower_bin.contains(&needle) {
                return TestClassification {
                    affinity: TestAffinity::HostLocal,
                    required_fixture: Some(deny.fixture),
                    reason: format!("hard local deny ({}): {}", deny.needle, deny.reason),
                };
            }
        }

        let mut best: Option<(u8, &AffinityRule)> = None;
        for rule in &self.rules {
            if !glob_match(&rule.repo_id, repo_id)
                || !glob_match(&rule.binary_id, binary_id)
                || !glob_match(&rule.test_id_pattern, test_name)
            {
                continue;
            }
            let specificity = pattern_specificity(&rule.repo_id)
                + pattern_specificity(&rule.binary_id)
                + pattern_specificity(&rule.test_id_pattern);
            match best {
                None => best = Some((specificity, rule)),
                Some((best_spec, best_rule)) => {
                    if specificity > best_spec
                        || (specificity == best_spec
                            && rule.affinity == TestAffinity::HostLocal
                            && best_rule.affinity == TestAffinity::RemotePortable)
                    {
                        best = Some((specificity, rule));
                    }
                }
            }
        }

        match best {
            Some((_, rule)) => TestClassification {
                affinity: rule.affinity,
                required_fixture: rule.required_fixture,
                reason: rule.reason.clone(),
            },
            None => TestClassification {
                affinity: TestAffinity::HostLocal,
                required_fixture: None,
                reason: "unclassified suite defaults to host-local until reviewed".to_string(),
            },
        }
    }
}

/// Classification decision for a single test case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestClassification {
    pub affinity: TestAffinity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_fixture: Option<LocalFixtureKind>,
    pub reason: String,
}

// Only an unlimited failure budget lets the second partition run after a
// failed first partition. The authorized argv already projects NEXTEST_PROFILE.
pub(super) fn fail_fast_disabled(
    invocation: &AuthorizedInvocation,
    snapshot: &SourceSnapshot,
    cargo_lock_rel: &str,
) -> bool {
    let mut args = invocation
        .remote_argv
        .iter()
        .map(String::as_str)
        .take_while(|a| *a != "--");
    let mut profile = "default";
    let mut disabled = None;
    while let Some(arg) = args.next() {
        match arg {
            "--no-fail-fast" | "--nff" => disabled = Some(true),
            "--fail-fast" | "--ff" => disabled = Some(false),
            "--max-fail" => return args.next() == Some("all"),
            "--profile" | "-P" => profile = args.next().unwrap_or_default(),
            _ => {
                if let Some(value) = arg.strip_prefix("--max-fail=") {
                    return value == "all";
                }
                if let Some(value) = arg
                    .strip_prefix("--profile=")
                    .or_else(|| arg.strip_prefix("-P"))
                {
                    profile = value.strip_prefix('=').unwrap_or(value);
                }
            }
        }
    }
    disabled.unwrap_or_else(|| {
        profile_runs_all(
            snapshot,
            cargo_lock_rel,
            invocation.nextest_config_rel_path.as_deref(),
            profile,
        )
        .unwrap_or(false)
    })
}

// Resolve the workspace default beside Cargo.lock. Never act on an
// unstaged config or one edited while the remote partition was running.
fn profile_runs_all(
    snapshot: &SourceSnapshot,
    cargo_lock_rel: &str,
    config_rel: Option<&str>,
    selected: &str,
) -> Option<bool> {
    let config = config_rel.map_or_else(
        || Path::new(cargo_lock_rel).with_file_name(".config/nextest.toml"),
        Into::into,
    );
    let digest = snapshot
        .entries
        .iter()
        .find(|e| Path::new(&e.path) == config)?
        .sha256
        .as_deref()?;
    let raw =
        read_regular_file_bounded(&snapshot.workspace_root.join(config), 4 * 1024 * 1024).ok()?;
    if sha256_hex(raw.as_bytes()) != digest {
        return None;
    }
    let doc = ImDocument::parse(raw).ok()?;
    let profiles = doc.get("profile")?.as_table_like()?;
    let mut profile = selected;
    // Bound inheritance even for a cyclic config.
    for _ in 0..profiles.len() {
        let settings = profiles.get(profile)?;
        if let Some(value) = settings.get("fail-fast") {
            return Some(
                value.as_bool() == Some(false)
                    || value.get("max-fail").and_then(Item::as_str) == Some("all"),
            );
        }
        if profile == "default" {
            break;
        }
        profile = settings
            .get("inherits")
            .and_then(Item::as_str)
            .unwrap_or("default");
    }
    None
}

/// Nextest `--run-ignored` selection policy preserved across remote & local partitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IgnoredPolicy {
    /// Run only non-ignored tests (default).
    Default,
    /// Run only ignored tests (`--run-ignored ignored-only` or `--run-ignored only`).
    IgnoredOnly,
    /// Run both normal and ignored tests (`--run-ignored all`).
    All,
}

/// Parse the active `--run-ignored` policy from `cargo nextest run` arguments.
#[must_use]
pub fn parse_ignored_policy(args: &[String]) -> IgnoredPolicy {
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--" {
            // Nextest also accepts libtest's ignored selection after `--`.
            while let Some(option) = args.next() {
                match option {
                    "--ignored" => return IgnoredPolicy::IgnoredOnly,
                    "--include-ignored" => return IgnoredPolicy::All,
                    "--skip" => {
                        args.next();
                    }
                    "--" => break,
                    _ => {}
                }
            }
            break;
        }
        let selection = if arg == "--run-ignored" {
            args.next()
        } else {
            arg.strip_prefix("--run-ignored=")
        };
        if let Some(value) = selection {
            return match value {
                "only" | "ignored-only" => IgnoredPolicy::IgnoredOnly,
                "all" => IgnoredPolicy::All,
                _ => IgnoredPolicy::Default,
            };
        }
    }
    IgnoredPolicy::Default
}

/// Parsed test entry from `cargo nextest list --message-format json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedNextestCase {
    pub id: TestId,
    pub package_name: String,
    pub binary_name: String,
    pub ignored: bool,
    pub filter_matches: bool,
}

/// Parse real `cargo nextest list --message-format json` output into structured test cases.
pub fn parse_nextest_list_json(raw_json: &str) -> Result<Vec<ListedNextestCase>> {
    let root: Value = serde_json::from_str(raw_json)
        .context("failed to parse `cargo nextest list --message-format json` output")?;
    let suites = root
        .get("rust-suites")
        .and_then(Value::as_object)
        .context("nextest list JSON missing `rust-suites` object")?;

    let mut cases = Vec::new();
    for (suite_key, suite_val) in suites {
        let Some(suite_obj) = suite_val.as_object() else {
            continue;
        };
        let binary_id = suite_obj
            .get("binary-id")
            .and_then(Value::as_str)
            .unwrap_or(suite_key.as_str())
            .to_string();
        let package_name = suite_obj
            .get("package-name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let binary_name = suite_obj
            .get("binary-name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let Some(testcases) = suite_obj.get("testcases").and_then(Value::as_object) else {
            continue;
        };
        for (test_name, tc_val) in testcases {
            let ignored = tc_val
                .get("ignored")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let filter_matches = tc_val
                .pointer("/filter-match/status")
                .and_then(Value::as_str)
                .is_none_or(|s| s == "matches");
            cases.push(ListedNextestCase {
                id: TestId {
                    binary_id: binary_id.clone(),
                    test_name: test_name.clone(),
                },
                package_name: package_name.clone(),
                binary_name: binary_name.clone(),
                ignored,
                filter_matches,
            });
        }
    }
    cases.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(cases)
}

/// Resolve one emitted `libtest-json-plus` `name` (`<prefix>$<test_name>`) into a canonical
/// nextest [`TestId`] using the listed suite metadata from `cargo nextest list --message-format json`.
///
/// Nextest's `libtest-json-plus` reporter emits `package::binary_name$test_name`, while canonical
/// `binary-id` values use `package` for library targets and `package::bin/binary_name` for binary
/// targets. When the emitted prefix matches a listed suite's `binary-id` directly, that exact ID
/// is preserved; otherwise a unique listed `(package_name::binary_name, test_name)` match maps to
/// its canonical `binary-id`. Unrecognized entries keep their raw prefix so unexpected tests fail
/// reconciliation.
#[must_use]
pub fn canonicalize_nextest_test_id(
    emitted_prefix: &str,
    test_name: &str,
    listed: &[ListedNextestCase],
) -> TestId {
    if listed.is_empty()
        || listed
            .iter()
            .any(|case| case.id.binary_id == emitted_prefix && case.id.test_name == test_name)
    {
        return TestId {
            binary_id: emitted_prefix.to_string(),
            test_name: test_name.to_string(),
        };
    }
    let mut matched_binary_ids = BTreeSet::new();
    for case in listed {
        if case.id.test_name != test_name {
            continue;
        }
        let emitted_alias = if !case.package_name.is_empty() && !case.binary_name.is_empty() {
            format!("{}::{}", case.package_name, case.binary_name)
        } else {
            case.binary_name.clone()
        };
        if emitted_alias == emitted_prefix {
            matched_binary_ids.insert(case.id.binary_id.as_str());
        }
    }
    let binary_id = if matched_binary_ids.len() == 1 {
        matched_binary_ids
            .into_iter()
            .next()
            .unwrap_or(emitted_prefix)
            .to_string()
    } else {
        emitted_prefix.to_string()
    };
    TestId {
        binary_id,
        test_name: test_name.to_string(),
    }
}

/// Parse observed executed `TestId`s from `cargo nextest run --message-format libtest-json-plus`
/// stdout lines (`{"type":"test","event":"ok"|"failed","name":"<prefix>$<test_name>"}`),
/// mapping libtest reporter names back to canonical nextest `binary-id` values using `listed`.
///
/// Ensures reconciliation verifies ACTUAL locally executed tests rather than assuming
/// planned tests ran (catching `--no-tests=pass` or silently skipped tests).
#[must_use]
pub fn parse_nextest_libtest_json_executed_with_inventory(
    stdout: &str,
    listed: &[ListedNextestCase],
) -> BTreeSet<TestId> {
    let mut executed = BTreeSet::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) != Some("test") {
            continue;
        }
        let Some(ev) = val.get("event").and_then(Value::as_str) else {
            continue;
        };
        if !matches!(ev, "ok" | "failed") {
            continue;
        }
        if let Some(full_name) = val.get("name").and_then(Value::as_str)
            && let Some((prefix, test_name)) = full_name.split_once('$')
        {
            executed.insert(canonicalize_nextest_test_id(prefix, test_name, listed));
        }
    }
    executed
}

/// Parse observed executed `TestId`s from `cargo nextest run --message-format libtest-json-plus`
/// stdout lines without suite-alias inventory remapping.
#[must_use]
pub fn parse_nextest_libtest_json_executed(stdout: &str) -> BTreeSet<TestId> {
    parse_nextest_libtest_json_executed_with_inventory(stdout, &[])
}

/// Combine any caller-supplied `-E` / `--filterset` expressions with a mandatory partition
/// `restriction` using logical intersection (`((u1) | (u2)) & (restriction)`), replacing the
/// caller's separate `-E` / `--filterset` flags so nextest's union semantics across multiple
/// `-E` flags cannot bypass the host-affinity or partition boundary.
/// Intersected nextest filterset result preserving the caller's original `-E` /
/// `--filterset` selection separately from the combined remote-restricted expression
/// so the worker's `cargo nextest list` inventory uses ONLY the user's filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntersectedNextestFilterset {
    /// Rewritten argv with `-E <combined_expr>` replacing caller filter flags.
    pub argv: Vec<String>,
    /// Exact combined filter expression written into `argv`.
    pub combined_expr: String,
    /// Union of the caller's original `-E` / `--filterset` flags, if any.
    pub user_filter_expr: Option<String>,
}

/// Intersect a nextest filterset `restriction` with any caller-supplied `-E` /
/// `--filterset` arguments, returning both the rewritten argv and the separated
/// user filter expression for inventory listing.
#[must_use]
pub fn intersect_nextest_filterset(
    argv: &[String],
    restriction: &str,
) -> IntersectedNextestFilterset {
    let mut out = Vec::with_capacity(argv.len() + 2);
    let mut user_filters = Vec::new();
    let mut idx = 0usize;
    let mut after_dash_dash = false;
    while idx < argv.len() {
        let cur = &argv[idx];
        if cur == "--" {
            after_dash_dash = true;
            out.push(cur.clone());
            idx += 1;
            continue;
        }
        if !after_dash_dash {
            if cur == "-E" || cur == "--filterset" {
                if let Some(val) = argv.get(idx + 1) {
                    user_filters.push(val.clone());
                    idx += 2;
                    continue;
                }
            } else if let Some(val) = cur
                .strip_prefix("--filterset=")
                .or_else(|| cur.strip_prefix("-E="))
            {
                user_filters.push(val.to_string());
                idx += 1;
                continue;
            } else if cur.starts_with("-E") && cur.len() > 2 {
                user_filters.push(cur[2..].to_string());
                idx += 1;
                continue;
            }
        }
        out.push(cur.clone());
        idx += 1;
    }

    let (user_filter_expr, combined_expr) = if user_filters.is_empty() {
        (None, restriction.to_string())
    } else {
        let user_union = user_filters
            .iter()
            .map(|expr| format!("({expr})"))
            .collect::<Vec<_>>()
            .join(" | ");
        let combined = format!("({user_union}) & ({restriction})");
        (Some(user_union), combined)
    };
    let insert_pos = out.iter().position(|a| a == "--").unwrap_or(out.len());
    out.splice(
        insert_pos..insert_pos,
        ["-E".to_string(), combined_expr.clone()],
    );
    IntersectedNextestFilterset {
        argv: out,
        combined_expr,
        user_filter_expr,
    }
}

#[must_use]
pub fn apply_intersected_nextest_filterset(argv: &[String], restriction: &str) -> Vec<String> {
    intersect_nextest_filterset(argv, restriction).argv
}

/// Probe interface for host-local hardware/service fixtures.
pub trait LocalFixtureProbe {
    /// Returns `true` if `fixture` is available on the local host.
    fn is_available(&self, fixture: LocalFixtureKind) -> bool;
}

/// Production host fixture probe inspecting live local environment/sysfs/sockets.
#[derive(Debug, Default, Clone, Copy)]
pub struct HostFixtureProbe;

impl LocalFixtureProbe for HostFixtureProbe {
    fn is_available(&self, fixture: LocalFixtureKind) -> bool {
        match fixture {
            LocalFixtureKind::Dbus => {
                std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
                    || Path::new("/run/dbus/system_bus_socket").exists()
            }
            LocalFixtureKind::KeyringOo7 => std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some(),
            LocalFixtureKind::Fido2Nitrokey => Path::new("/dev/hidraw0").exists(),
            LocalFixtureKind::WaylandX11Vulkan => {
                std::env::var_os("WAYLAND_DISPLAY").is_some()
                    || std::env::var_os("DISPLAY").is_some()
                    || Path::new("/dev/dri/renderD128").exists()
            }
            LocalFixtureKind::AdbUsb => {
                which::which("adb").is_ok() || Path::new("/dev/bus/usb").exists()
            }
            LocalFixtureKind::SysfsHwmon => Path::new("/sys/class/hwmon").is_dir(),
            LocalFixtureKind::SystemdUser => std::env::var_os("XDG_RUNTIME_DIR")
                .is_some_and(|rt| Path::new(&rt).join("systemd").exists()),
            LocalFixtureKind::CgroupsPsi => {
                Path::new("/sys/fs/cgroup/cgroup.controllers").exists()
                    && Path::new("/proc/pressure/memory").exists()
            }
            LocalFixtureKind::LocalPostgres => {
                std::env::var_os("DATABASE_URL").is_some()
                    || std::env::var_os("PGHOST").is_some()
                    || Path::new("/run/postgresql").is_dir()
            }
            LocalFixtureKind::LocalClickHouse => {
                std::env::var_os("CLICKHOUSE_URL").is_some()
                    || std::env::var_os("CLICKHOUSE_HOST").is_some()
            }
        }
    }
}

/// Static fixture probe useful for deterministic tests.
#[derive(Debug, Default, Clone)]
pub struct StaticFixtureProbe {
    pub available: BTreeSet<LocalFixtureKind>,
}

impl LocalFixtureProbe for StaticFixtureProbe {
    fn is_available(&self, fixture: LocalFixtureKind) -> bool {
        self.available.contains(&fixture)
    }
}

/// A host-local test whose required local fixture is missing (reported `blocked`, never passed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockedTest {
    pub id: TestId,
    pub missing_fixture: LocalFixtureKind,
    pub reason: String,
}

/// Disjoint partition of the requested nextest inventory into remote, local, and blocked sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestPartitionPlan {
    pub policy_version: u32,
    pub repo_id: String,
    pub requested_inventory: BTreeSet<TestId>,
    pub remote_tests: BTreeSet<TestId>,
    pub local_tests: BTreeSet<TestId>,
    pub blocked_tests: Vec<BlockedTest>,
    pub classifications: BTreeMap<String, TestClassification>,
    #[serde(skip)]
    pub listed_cases: Vec<ListedNextestCase>,
}

impl TestPartitionPlan {
    /// Build a nextest filter payload selecting ONLY `remote_tests` (sent in `StartRequest.testFilter`).
    #[must_use]
    pub fn remote_filter_payload(&self) -> Value {
        let selectors: Vec<Value> = self
            .remote_tests
            .iter()
            .map(|t| {
                let mut filter = String::new();
                t.push_filter(&mut filter);
                serde_json::json!({
                    "binaryId": t.binary_id,
                    "testName": t.test_name,
                    "filterExpr": filter,
                })
            })
            .collect();
        serde_json::json!({
            "policyVersion": self.policy_version,
            "repoId": self.repo_id,
            "remoteCount": self.remote_tests.len(),
            "localCount": self.local_tests.len(),
            "blockedCount": self.blocked_tests.len(),
            "filterExpr": Self::build_nextest_filter_expr(&self.remote_tests),
            "selectors": selectors,
        })
    }

    /// Build a single combined `cargo nextest` `-E` filter expression for `tests`.
    #[must_use]
    pub fn build_nextest_filter_expr(tests: &BTreeSet<TestId>) -> Option<String> {
        if tests.is_empty() {
            return None;
        }
        let mut expr = String::new();
        for test in tests {
            if !expr.is_empty() {
                expr.push_str(" | ");
            }
            expr.push('(');
            test.push_filter(&mut expr);
            expr.push(')');
        }
        Some(expr)
    }
}

/// Partition a parsed nextest test list into disjoint remote, local, and blocked sets.
#[must_use]
pub fn partition_nextest_inventory(
    repo_id: &str,
    listed: &[ListedNextestCase],
    ignored_policy: IgnoredPolicy,
    policy: &HostAffinityPolicy,
    probe: &dyn LocalFixtureProbe,
) -> TestPartitionPlan {
    let mut requested_inventory = BTreeSet::new();
    let mut remote_tests = BTreeSet::new();
    let mut local_tests = BTreeSet::new();
    let mut blocked_tests = Vec::new();
    let mut classifications = BTreeMap::new();

    for case in listed {
        if !case.filter_matches {
            continue;
        }
        let selected_by_ignored = match ignored_policy {
            IgnoredPolicy::Default => !case.ignored,
            IgnoredPolicy::IgnoredOnly => case.ignored,
            IgnoredPolicy::All => true,
        };
        if !selected_by_ignored {
            continue;
        }

        requested_inventory.insert(case.id.clone());
        let cls = policy.classify(repo_id, &case.id.binary_id, &case.id.test_name);
        let key = format!("{}::{}", case.id.binary_id, case.id.test_name);
        match cls.affinity {
            TestAffinity::RemotePortable => {
                remote_tests.insert(case.id.clone());
            }
            TestAffinity::HostLocal => {
                if let Some(fixture) = cls.required_fixture
                    && !probe.is_available(fixture)
                {
                    blocked_tests.push(BlockedTest {
                        id: case.id.clone(),
                        missing_fixture: fixture,
                        reason: format!(
                            "missing required local fixture `{}` ({})",
                            fixture.as_str(),
                            cls.reason
                        ),
                    });
                } else {
                    local_tests.insert(case.id.clone());
                }
            }
        }
        classifications.insert(key, cls);
    }

    TestPartitionPlan {
        policy_version: policy.version,
        repo_id: repo_id.to_string(),
        requested_inventory,
        remote_tests,
        local_tests,
        blocked_tests,
        classifications,
        listed_cases: listed.to_vec(),
    }
}

/// Final reconciled outcome of `(executed_remote ⊎ executed_local)` vs `requested_inventory`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReconciliationStatus {
    Passed,
    Failed,
    Blocked,
}

/// Complete reconciliation report verifying disjointness and exact inventory coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartitionReconciliation {
    pub status: ReconciliationStatus,
    pub exit_code: i32,
    pub requested_count: usize,
    pub remote_executed_count: usize,
    pub local_executed_count: usize,
    pub blocked_count: usize,
    pub overlap: Vec<TestId>,
    pub missing: Vec<TestId>,
    pub unexpected: Vec<TestId>,
    pub blocked: Vec<BlockedTest>,
}

/// Reconcile `(executed_remote ⊎ executed_local)` against `plan.requested_inventory`.
pub fn reconcile_partitions(
    plan: &TestPartitionPlan,
    executed_remote: &BTreeSet<TestId>,
    executed_local: &BTreeSet<TestId>,
    remote_exit_code: i32,
    local_exit_code: i32,
) -> Result<PartitionReconciliation> {
    let overlap: Vec<TestId> = executed_remote
        .intersection(executed_local)
        .cloned()
        .collect();

    let blocked_set: BTreeSet<TestId> = plan.blocked_tests.iter().map(|b| b.id.clone()).collect();
    let mut covered = BTreeSet::new();
    covered.extend(executed_remote.iter().cloned());
    covered.extend(executed_local.iter().cloned());
    covered.extend(blocked_set.iter().cloned());

    let missing: Vec<TestId> = plan
        .requested_inventory
        .difference(&covered)
        .cloned()
        .collect();
    let unexpected: Vec<TestId> = executed_remote
        .difference(&plan.remote_tests)
        .chain(executed_local.difference(&plan.local_tests))
        .cloned()
        .collect();

    let (status, exit_code) =
        if !overlap.is_empty() || !missing.is_empty() || !unexpected.is_empty() {
            (ReconciliationStatus::Failed, 1)
        } else if !plan.blocked_tests.is_empty() {
            (ReconciliationStatus::Blocked, 2)
        } else if remote_exit_code != 0 {
            (ReconciliationStatus::Failed, remote_exit_code)
        } else if local_exit_code != 0 {
            (ReconciliationStatus::Failed, local_exit_code)
        } else {
            (ReconciliationStatus::Passed, 0)
        };

    let rec = PartitionReconciliation {
        status,
        exit_code,
        requested_count: plan.requested_inventory.len(),
        remote_executed_count: executed_remote.len(),
        local_executed_count: executed_local.len(),
        blocked_count: plan.blocked_tests.len(),
        overlap,
        missing,
        unexpected,
        blocked: plan.blocked_tests.clone(),
    };

    if !rec.overlap.is_empty() {
        bail!(
            "nextest partition invariant violated: {} test(s) executed both remotely and locally",
            rec.overlap.len()
        );
    }
    Ok(rec)
}

fn pattern_specificity(pat: &str) -> u8 {
    if pat == "*" {
        0
    } else if pat.contains('*') {
        1
    } else {
        2
    }
}

/// Simple `*` glob matching for policy keys (`repo_id`, `binary_id`, `test_id_pattern`).
#[must_use]
pub fn glob_match(pattern: &str, value: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if !pattern.contains('*') {
        return pattern == value;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut remainder = value;
    if let Some(first) = parts.first()
        && !first.is_empty()
    {
        let Some(rest) = remainder.strip_prefix(first) else {
            return false;
        };
        remainder = rest;
    }
    if let Some(last) = parts.last()
        && !last.is_empty()
    {
        let Some(rest) = remainder.strip_suffix(last) else {
            return false;
        };
        remainder = rest;
    }
    for middle in &parts[1..parts.len().saturating_sub(1)] {
        if middle.is_empty() {
            continue;
        }
        let Some(idx) = remainder.find(middle) else {
            return false;
        };
        remainder = &remainder[idx + middle.len()..];
    }
    true
}
