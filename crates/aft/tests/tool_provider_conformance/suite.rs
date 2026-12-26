//! The published conformance suite against the real module, one run per test.

use super::*;

async fn pwsh_catalog_checks(preset: &'static str) {
    if !powershell_catalog_case_available() {
        return;
    }
    let subject = || Subject::new(Some(preset)).with_catalog_powershell();
    assert_legacy_probe_wire_bytes(subject()).await;
    conformance_inventory(subject().catalog_only()).await;
}

#[tokio::test]
async fn pwsh_catalog_runs_legacy_wire_and_conformance_checks_for_head() {
    pwsh_catalog_checks("head").await;
}

#[tokio::test]
async fn pwsh_catalog_runs_legacy_wire_and_conformance_checks_for_worker() {
    pwsh_catalog_checks("worker").await;
}

#[tokio::test]
async fn pwsh_catalog_runs_legacy_wire_and_conformance_checks_for_reader() {
    pwsh_catalog_checks("reader").await;
}

#[tokio::test]
async fn slice_a_real_module_conformance_inventory() {
    conformance_inventory(Subject::head().catalog_only()).await;
}

/// The published conformance suite passes for the catalog preset. Every preset
/// AFT serves has its own test below, so that CI can run them side by side.
/// Each one is a complete catalog, refuses an
/// undefined preset, and admits its own quick call and schema pins. The shell
/// presets also pass every held-call, withdraw and late-results case, and,
/// when built with `test-timing-hooks`, the two crash cases that need its
/// kill hook.
async fn preset_passes_the_conformance_suite(preset: &'static str) {
    conformance_inventory(Subject::new(Some(preset))).await;
}

#[tokio::test]
async fn catalog_preset_head_passes_the_conformance_suite() {
    preset_passes_the_conformance_suite("head").await;
}

#[tokio::test]
async fn catalog_preset_worker_passes_the_conformance_suite() {
    preset_passes_the_conformance_suite("worker").await;
}

#[tokio::test]
async fn catalog_preset_reader_passes_the_conformance_suite() {
    preset_passes_the_conformance_suite("reader").await;
}

/// Runs the published suite against the real module and compares its case
/// outcomes with the inventory pinned in the fixture for this preset and this
/// build: `hooks` when the crash kill hook is compiled in, `no_hooks`
/// otherwise. The runner combines declared capabilities with capabilities
/// inferred from live discovery, including the preset-less catalog's list.
/// The feature-off build skips the cases that need `approval_execution`.
///
/// AFT requires a preset on scoped tool calls. `Route::adapt_preset` adds
/// the subject's preset because the conformance runner does not send one.
async fn conformance_inventory(mut subject: Subject) {
    use cortexkit_role_tool_provider_conformance::{CaseOutcome, SuiteVerdict, CASES};
    subject.catalog_text_override = true;
    let fixtures: Value =
        serde_json::from_str(include_str!("../fixtures/tool_provider_conformance.json")).unwrap();
    let build = if cfg!(feature = "test-timing-hooks") {
        "hooks"
    } else {
        "no_hooks"
    };
    let inventory = &fixtures["slice_b"]["presets"][subject.preset.unwrap_or("head")][build];
    let expected =
        |field: &str| serde_json::from_value::<BTreeSet<String>>(inventory[field].clone()).unwrap();
    let (mut expected_enabled, mut expected_skipped, mut expected_inapplicable) = (
        expected("enabled_cases"),
        expected("skipped_cases"),
        expected("inapplicable_cases"),
    );
    expected_skipped.extend(super::versions::CASES.map(str::to_owned));
    if !cfg!(all(unix, feature = "test-hooks")) {
        let unavailable = expected_enabled
            .iter()
            .filter(|case| case.starts_with("reply_custody_"))
            .cloned()
            .collect::<Vec<_>>();
        for case in unavailable {
            expected_enabled.remove(&case);
            expected_skipped.insert(case);
        }
    }
    if !cfg!(feature = "test-hooks") || cfg!(windows) {
        let unavailable: Vec<_> = expected_enabled
            .iter()
            .filter(|name| name.starts_with("call_yield_") || name.starts_with("held_release_"))
            .cloned()
            .collect();
        for name in unavailable {
            expected_enabled.remove(&name);
            expected_inapplicable.insert(name);
        }
    }
    if cfg!(windows) {
        for case in stop_session::CASES {
            expected_enabled.remove(case);
            expected_inapplicable.insert(case.to_owned());
        }
    }
    if subject.catalog_only {
        for case in CASES {
            if !expected_enabled.contains(case.name) {
                continue;
            }
            if ["call_yield_", "held_release_", "stop_session_"]
                .iter()
                .any(|family| case.name.starts_with(family))
            {
                expected_enabled.remove(case.name);
                expected_inapplicable.insert(case.name.to_owned());
            } else if case.requires.iter().any(|need| CALL_LIFE.contains(need)) {
                expected_enabled.remove(case.name);
                expected_skipped.insert(case.name.to_owned());
            }
        }
    }
    // Case IDs are pinned from the conformance crate: the inventory names
    // every case the crate runs, each exactly once.
    let every: BTreeSet<String> = CASES.iter().map(|case| case.name.to_string()).collect();
    assert!(expected_enabled.is_disjoint(&expected_skipped));
    assert!(expected_enabled.is_disjoint(&expected_inapplicable));
    assert!(expected_skipped.is_disjoint(&expected_inapplicable));
    assert_eq!(
        expected_enabled
            .iter()
            .chain(&expected_skipped)
            .chain(&expected_inapplicable)
            .cloned()
            .collect::<BTreeSet<_>>(),
        every
    );
    let declared: BTreeSet<String> = subject
        .capabilities()
        .into_iter()
        .map(|capability| capability.name().to_string())
        .collect();
    let mut capabilities = expected("capabilities");
    if !cfg!(all(unix, feature = "test-hooks")) {
        capabilities.retain(|cap| !cap.starts_with("reply_custody"));
    }
    if subject.catalog_only {
        for capability in CALL_LIFE {
            capabilities.remove(capability.name());
        }
    }
    assert_eq!(declared, capabilities);
    let dir = tempfile::tempdir().unwrap();
    let run_dir = dir.path().join("run");
    #[cfg(feature = "test-hooks")]
    let yield_release = yield_fixture::ReleaseGuard(&subject);
    let report = cortexkit_role_tool_provider_conformance::run_suite(&subject, &run_dir)
        .await
        .unwrap();
    #[cfg(feature = "test-hooks")]
    drop(yield_release);
    subject.assert_catalog_powershell_fixture_policy();
    let mut enabled = BTreeSet::new();
    let mut skipped = BTreeSet::new();
    let mut inapplicable = BTreeSet::new();
    let mut failed = BTreeSet::new();
    for case in &report.cases {
        match &case.outcome {
            CaseOutcome::Skipped { .. } => {
                skipped.insert(case.case.to_string());
            }
            // An optional promise AFT does not make, such as a manifest
            // capability it does not declare.
            CaseOutcome::Inapplicable { .. } => {
                inapplicable.insert(case.case.to_string());
            }
            CaseOutcome::Passed => {
                enabled.insert(case.case.to_string());
            }
            CaseOutcome::Failed { reason } => {
                enabled.insert(case.case.to_string());
                failed.insert(case.case.to_string());
                eprintln!(
                    "FAIL {}: {}",
                    case.case,
                    reason.chars().take(400).collect::<String>()
                );
            }
        }
    }
    if !failed.is_empty()
        || enabled != expected_enabled
        || skipped != expected_skipped
        || inapplicable != expected_inapplicable
    {
        // The runner drops the provider before returning the report, so
        // Process::drop cannot print stderr for the assertions below.
        let path = run_dir.join("main").join("daemon.stderr");
        eprintln!(
            "conformance daemon stderr for {}:\n{}",
            path.display(),
            std::fs::read_to_string(&path).unwrap_or_else(|error| error.to_string())
        );
    }
    assert_eq!(enabled, expected_enabled);
    assert_eq!(skipped, expected_skipped);
    assert_eq!(inapplicable, expected_inapplicable);
    for case in std::iter::once("held_release_after_restart_yield").chain(stop_session::CASES) {
        if expected_enabled.contains(case) {
            assert_eq!(report.outcome(case), Some(&CaseOutcome::Passed), "{case}");
            eprintln!(
                "{} ({build}): {case} PASS",
                subject.preset.unwrap_or("head")
            );
        }
    }
    for case in [
        "tool_result_v1_valid",
        "tool_result_legacy_route_unchanged",
        "catalog_tools_narrowed",
        "catalog_tools_refused",
        "catalog_direct_narrowed",
        "catalog_direct_refused",
        "catalog_text_override_applied",
        "catalog_text_override_refused",
        "catalog_schemas_portable",
        "catalog_notice_templates",
    ] {
        assert_eq!(report.outcome(case), Some(&CaseOutcome::Passed));
        eprintln!(
            "{} ({build}): {case} PASS",
            subject.preset.unwrap_or("head")
        );
    }
    // Every route is bound with role_versions {"tool-provider": "v1"}, so the
    // real module admits these calls under the v1 grammar. Every enabled case
    // must pass; the provider conforms for the capabilities it declares and
    // the skipped ones remain undeclared.
    assert!(failed.is_empty(), "failed conformance cases: {failed:?}");
    assert_eq!(
        report.outcome("catalog_listed_presets_served"),
        Some(&CaseOutcome::Passed),
        "the live preset list must enable and pass the served-presets case"
    );
    eprintln!(
        "v1 binds ({build}): {} passed, {} failed, {} capability skips, {} not applicable, {} kills",
        enabled.len() - failed.len(),
        failed.len(),
        skipped.len(),
        inapplicable.len(),
        report.kills.len()
    );
    assert!(
        matches!(
            report.verdict,
            SuiteVerdict::ConformingForDeclaredCapabilities { .. }
        ),
        "{:?}",
        report.verdict
    );
    // A selected crash case kills the module: the verdict then rests on at
    // least one kill that ended a real process.
    let crashes = expected_enabled
        .iter()
        .filter(|case| case.starts_with("crash_"))
        .count();
    assert_eq!(report.kills.len(), crashes, "{:?}", report.kills);
    if crashes > 0 {
        assert!(
            report
                .kills
                .iter()
                .any(|kill| kill.mechanism.is_real_process_kill()),
            "{:?}",
            report.kills
        );
    }
}
