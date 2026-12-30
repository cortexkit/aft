//! Read-only diagnoses from evidence the serving process already keeps.

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use subc_protocol::{
    scope::{ScopeKind, ScopeStamp},
    ErrorBody,
};

use super::health::{
    dependencies::{Condition, BUS_DETAIL, BUS_UNREACHABLE},
    FINDINGS_SNAPSHOT_MAX_AGE_MS, HEALTH_BUILD_STALL_MS,
};

pub(super) const OPERATION: &str = "diagnostics.findings";

const DEFAULT_WINDOW_MS: u64 = 21_600_000;
const MAX_WINDOW_MS: u64 = 604_800_000;
const BODY_LIMIT: usize = 65_536;

#[derive(Debug, Default, Deserialize)]
struct Params {
    window_ms: Option<u64>,
}

fn window_ms(params: &Value) -> Result<u64, String> {
    let params: Params = serde_json::from_value(if params.is_null() {
        json!({})
    } else {
        params.clone()
    })
    .map_err(|_| {
        "diagnostics.findings params must be an object with an integer window_ms".to_owned()
    })?;
    let window = params.window_ms.unwrap_or(DEFAULT_WINDOW_MS);
    if !(1..=MAX_WINDOW_MS).contains(&window) {
        return Err("window_ms must be between 1 and 604800000 milliseconds".to_owned());
    }
    Ok(window)
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
enum Severity {
    Error,
    #[serde(alias = "warning")]
    Warn,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct Finding {
    check: String,
    key: String,
    severity: Severity,
    count: u64,
    first_seen_ms: u64,
    last_seen_ms: u64,
    summary: String,
    samples: Vec<Value>,
    hint: String,
}

pub(super) fn is_request(body: &Value) -> bool {
    body.get("method")
        .or_else(|| body.get("op"))
        .and_then(Value::as_str)
        == Some(OPERATION)
}

fn admission_refusal() -> ErrorBody {
    ErrorBody::new(
        "permission_denied",
        "diagnostics.findings requires an authorized agent head or daemon-stamped flow route",
    )
}

pub(super) fn is_flow_scope(scope: &ScopeStamp) -> bool {
    scope
        .attributes
        .flow_id
        .as_ref()
        .is_some_and(|id| !id.is_empty())
}

fn authorized_scope(scope: &ScopeStamp, now_ms: u64) -> bool {
    scope.owner_authorized
        && scope.scope_epoch != 0
        && scope.expires_at_ms.is_none_or(|at| at > now_ms)
        && !aft_base::scope_policy::is_coding_worker(scope)
        && scope.attributes.on_behalf_of_agent.is_none()
        && scope.attributes.run_id.is_none()
}

fn authorized_flow(scope: &ScopeStamp, now_ms: u64) -> bool {
    is_flow_scope(scope) && authorized_scope(scope, now_ms)
}

// The daemon owns scope authority: do not duplicate its owner or carrier list.
// This admits only manifest-declared read-only flow operations; adding a more
// privileged flow operation requires reviewing this admission boundary.
pub(super) fn admit_flow(scope: Option<&ScopeStamp>) -> Result<(), ErrorBody> {
    let now = now_ms()?;
    if scope.is_some_and(|scope| authorized_flow(scope, now)) {
        Ok(())
    } else {
        Err(admission_refusal())
    }
}

fn now_ms() -> Result<u64, ErrorBody> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .map_err(|_| ErrorBody::new("clock_unavailable", "Unix-epoch clock unavailable"))
}

fn admit(scope: Option<&ScopeStamp>, now_ms: u64) -> Result<(), ErrorBody> {
    let scope = scope.ok_or_else(admission_refusal)?;
    if authorized_flow(scope, now_ms)
        || (authorized_scope(scope, now_ms)
            && scope.kind == ScopeKind::Head
            && scope
                .attributes
                .agent_id
                .as_ref()
                .is_some_and(|id| !id.is_empty()))
    {
        Ok(())
    } else {
        Err(admission_refusal())
    }
}

pub(super) async fn dispatch(
    tx: &super::WriterSender,
    metrics: &super::DispatchPathMetrics,
    frame: &super::Frame,
    scope: Option<&ScopeStamp>,
    envelope: &Value,
    cache: &super::HealthRollupCache,
    executor: &crate::context::Executor,
) -> Result<(), super::SubcError> {
    match reply(scope, envelope, cache, executor) {
        Err(error) => super::send_provider_error(tx, metrics, frame, error).await,
        Ok(body) => {
            let response = super::Frame::build_with_version(
                frame.header.ver,
                super::FrameType::Response,
                frame.header.flags,
                frame.header.channel,
                frame.header.epoch,
                frame.header.corr,
                serde_json::to_vec(&body).map_err(super::SubcError::Json)?,
            )
            .map_err(super::SubcError::FrameBuild)?;
            super::send_reliable_writer_frame(tx, metrics, response, "diagnostics findings").await
        }
    }
}

fn reply(
    scope: Option<&ScopeStamp>,
    envelope: &Value,
    cache: &super::HealthRollupCache,
    executor: &crate::context::Executor,
) -> Result<Value, ErrorBody> {
    let now = now_ms()?;
    admit(scope, now)?;
    let window = window_ms(&envelope["params"])
        .map_err(|message| ErrorBody::new("invalid_params", message))?;
    let mut findings = cache.findings(now);
    collect_dependencies(cache.dependency_conditions(), now, &mut findings);
    collect_executor(
        &super::health::dispatch_liveness_metrics(executor),
        now,
        &mut findings,
    );
    collect_cold_waits(
        crate::cold_build_limiter::global_limiter().try_overdue_waits(now, LIVENESS_BOUND_MS),
        now,
        &mut findings,
    );
    collect_floor_refusals(
        crate::persisted_format::try_floor_refusal_counts(),
        now,
        &mut findings,
    );
    Ok(bounded_body(Findings {
        generated_at_ms: now,
        window_ms: window,
        findings,
    }))
}

fn collect_dependencies(
    conditions: impl Iterator<Item = Condition>,
    now: u64,
    findings: &mut Vec<Finding>,
) {
    for dependency in conditions {
        findings.push(match dependency {
            Condition::BusUnreachable(elapsed) => condition(
                "bus",
                BUS_UNREACHABLE,
                Severity::Warn,
                1,
                now.saturating_sub(elapsed.as_millis().try_into().unwrap_or(u64::MAX)),
                now,
                BUS_DETAIL,
                vec![],
                "Check ck-bus availability and AFT's bus connection. AFT retries automatically.",
            ),
            Condition::MissingDaemonFeature(feature) => condition(
                "daemon_feature",
                feature.name,
                Severity::Warn,
                1,
                now,
                now,
                &feature.detail(),
                vec![],
                "Check the daemon's advertised features; use a daemon that advertises this feature.",
            ),
        });
    }
}

fn collect_cold_waits(
    waits: Result<(u64, u64), &'static str>,
    now: u64,
    findings: &mut Vec<Finding>,
) {
    match waits {
        Ok((count, first)) if count > 0 => findings.push(condition("cold_build_slot_waits", "overdue", Severity::Warn, count, first, now,
            "Cold-build slot waiters exceed the 60-second diagnostic bound.", vec![json!({"bound_ms": LIVENESS_BOUND_MS})],
            "Read health cold_build_limiter and indexing for current slot holders; completed waits are not retained.")),
        Ok(_) => {},
        Err(reason) => findings.push(unknown("cold_build_slot_waits", reason, now)),
    }
}

fn collect_floor_refusals(
    counts: Option<std::collections::BTreeMap<String, u64>>,
    now: u64,
    findings: &mut Vec<Finding>,
) {
    match counts {
        Some(counts) => {
            for (key, count) in counts {
                findings.push(condition("storage_reader_floor", &key, Severity::Error, count, now, now,
                "Storage is refused by its reader floor.", vec![], "Read status storage refusal details; use a reader compatible with the recorded floor."));
            }
        }
        None => findings.push(unknown(
            "storage_reader_floor",
            "registry_busy_poisoned_or_scan_deadline",
            now,
        )),
    }
}

const LIVENESS_BOUND_MS: u64 = 60_000;

#[allow(clippy::too_many_arguments)]
fn condition(
    check: &str,
    key: &str,
    severity: Severity,
    count: u64,
    first: u64,
    now: u64,
    summary: &str,
    samples: Vec<Value>,
    hint: &str,
) -> Finding {
    Finding {
        check: check.to_owned(),
        key: key.to_owned(),
        severity,
        count,
        first_seen_ms: first.min(now),
        last_seen_ms: now,
        summary: summary.to_owned(),
        samples,
        hint: hint.to_owned(),
    }
}

fn unknown(check: &str, reason: &str, now: u64) -> Finding {
    condition(
        check,
        &format!("unavailable/{reason}"),
        Severity::Error,
        1,
        now,
        now,
        "AFT could not determine this check from its recorded evidence.",
        vec![json!({"reason": reason})],
        "Read AFT health for evidence availability; an unavailable check is not a healthy result.",
    )
}

fn root_scan_deadline(unexamined: usize, now: u64) -> Finding {
    Finding {
        severity: Severity::Warn,
        count: unexamined as u64,
        ..unknown("root_health", "root_scan_deadline", now)
    }
}

fn root_key(root: &Value) -> String {
    let label = root["project_root"].as_str().unwrap_or("unidentified-root");
    format!("{:x}", Sha256::digest(label.as_bytes()))
}

#[cfg(feature = "test-hooks")]
#[derive(Clone, Copy)]
struct RootScanClock {
    elapsed: Duration,
    budget: Option<Duration>,
}

#[cfg(feature = "test-hooks")]
thread_local! {
    static ROOT_SCAN_CLOCK_FOR_TEST: std::cell::Cell<Option<RootScanClock>> = const { std::cell::Cell::new(None) };
}

#[cfg(feature = "test-hooks")]
pub fn with_root_scan_clock_for_test<T>(
    elapsed: Duration,
    budget: Option<Duration>,
    run: impl FnOnce() -> T,
) -> T {
    struct RestoreClock(Option<RootScanClock>);
    impl Drop for RestoreClock {
        fn drop(&mut self) {
            ROOT_SCAN_CLOCK_FOR_TEST.set(self.0);
        }
    }

    let _restore =
        RestoreClock(ROOT_SCAN_CLOCK_FOR_TEST.replace(Some(RootScanClock { elapsed, budget })));
    run()
}

pub(super) fn from_health(
    metrics: &Value,
    age_ms: Option<u64>,
    stale_reason: Option<&str>,
    now: u64,
    index_plane_outages: &[super::health::index_planes::IndexPlaneOutage],
) -> Vec<Finding> {
    let started_at = Instant::now();
    let budget = Duration::from_millis(20);
    #[cfg(feature = "test-hooks")]
    let clock = ROOT_SCAN_CLOCK_FOR_TEST.get();
    #[cfg(feature = "test-hooks")]
    let budget = clock.and_then(|clock| clock.budget).unwrap_or(budget);
    let deadline = started_at + budget;
    from_health_with_budget(
        metrics,
        age_ms,
        stale_reason,
        now,
        index_plane_outages,
        || {
            let now = Instant::now();
            #[cfg(feature = "test-hooks")]
            let now = clock.map_or(now, |clock| started_at + clock.elapsed);
            now >= deadline
        },
    )
}

fn from_health_with_budget(
    metrics: &Value,
    age_ms: Option<u64>,
    stale_reason: Option<&str>,
    now: u64,
    index_plane_outages: &[super::health::index_planes::IndexPlaneOutage],
    mut exhausted: impl FnMut() -> bool,
) -> Vec<Finding> {
    let mut findings = vec![];
    if stale_reason.is_some() || age_ms.is_none_or(|age| age > FINDINGS_SNAPSHOT_MAX_AGE_MS) {
        findings.push(unknown(
            "health_snapshot",
            stale_reason.unwrap_or("snapshot_older_than_30s_or_unmeasured"),
            now,
        ));
        return findings;
    }
    let observed = now.saturating_sub(age_ms.unwrap_or(0));
    for outage in index_plane_outages {
        findings.push(condition(
            "index_plane_outage",
            outage.plane,
            Severity::Error,
            outage.root_count as u64,
            observed.saturating_sub(outage.elapsed_ms),
            now,
            &outage.summary(),
            vec![json!({"reason": outage.reason, "roots": outage.reason_count})],
            "See index_plane_counts in AFT's health report, and each project's index details.",
        ));
    }
    // Omitted diagnostic evidence is still unknown. The caller must supply the
    // complete in-memory snapshot, never the size-budgeted presentation report.
    for field in ["root_details_omitted", "cache_unavailable_omitted"] {
        if metrics[field].as_u64().unwrap_or(0) > 0 {
            findings.push(unknown("health_snapshot", field, now));
        }
    }
    match metrics["embedding_backend"]["available"].as_bool() {
        // Planned downtime is information in health, not a warn/error finding.
        Some(false) if metrics["embedding_backend"]["state"] == "paused" && metrics["embedding_backend"]["pause_cause"] == "lane_paused" => {},
        Some(false) => findings.push(condition("semantic_backend", "unavailable", Severity::Error, 1,
            metrics["embedding_backend"]["since_ms"].as_u64().unwrap_or(observed), now,
            "The semantic embedding backend is unavailable.", vec![],
            "Read health embedding_backend and semantic_index; inspect synapse availability and retry state.")),
        Some(true) => {},
        None => findings.push(unknown("semantic_backend", "backend_state_unmeasured", now)),
    }
    if let Some(roots) = metrics["roots"].as_array() {
        let mut roots_in_grace = 0;
        'roots: for (index, root) in roots.iter().enumerate() {
            // Count the current root too if its evidence scan was interrupted.
            let unexamined = roots.len() - index;
            if exhausted() {
                findings.push(root_scan_deadline(unexamined, now));
                break;
            }
            let key = root_key(root);
            if let Some(reserves) = root["view_disk_full"].as_object() {
                for (plane, reserve) in reserves {
                    if let Some(message) = reserve["message"].as_str() {
                        findings.push(condition(
                            "disk_full",
                            &format!("{key}/{plane}"),
                            Severity::Warn,
                            1,
                            observed,
                            now,
                            message,
                            vec![json!({"code": reserve["code"]})],
                            "",
                        ));
                    }
                }
            }
            let evidence = &root["diagnostics_evidence"];
            let busy = root["state"] == "busy";
            if busy || !evidence.is_object() {
                let elapsed = root["diagnostics_unavailable_elapsed_ms"]
                    .as_u64()
                    .unwrap_or(0);
                // Bind and cold index construction can delay health evidence.
                // Use the same grace period as the callgraph build stall check.
                if elapsed >= HEALTH_BUILD_STALL_MS {
                    let reason = if busy { "busy" } else { "unhosted" };
                    findings.push(condition(
                        "root_health",
                        &format!("unavailable/{key}/busy_or_unhosted"),
                        Severity::Warn,
                        1,
                        observed.saturating_sub(elapsed),
                        now,
                        &format!(
                            "A root's health evidence has been unavailable for {} seconds.",
                            elapsed / 1000
                        ),
                        vec![json!({"reason": reason, "elapsed_ms": elapsed})],
                        "Read AFT health for roots still busy or not hosting evidence.",
                    ));
                } else {
                    roots_in_grace += 1;
                }
                continue;
            }
            if root["cache_unavailable_reason"].as_str().is_some() {
                findings.push(condition(
                    "storage_open",
                    &key,
                    Severity::Error,
                    1,
                    observed,
                    now,
                    "A root's storage is unavailable, including possible reader-floor refusal.",
                    vec![],
                    "Read health cache_unavailable_reason and status storage refusal details.",
                ));
            }
            if let Some(reason) = evidence["build_breaker_error"].as_str() {
                findings.push(unknown("build_breaker", &format!("{key}/{reason}"), now));
            } else if let Some(domains) = root["suspended_domains"].as_array() {
                for domain in domains {
                    if exhausted() {
                        findings.push(root_scan_deadline(unexamined, now));
                        break 'roots;
                    }
                    let domain_name = domain["domain"].as_str().unwrap_or("unknown");
                    // Hash labels rather than returning roots, custom server names or error text.
                    let domain_key = format!("{key}/{:x}", Sha256::digest(domain_name.as_bytes()));
                    findings.push(condition("build_breaker", &domain_key, Severity::Error, 1,
                        observed.saturating_sub(domain["age_s"].as_u64().unwrap_or(0).saturating_mul(1000)), now,
                        "A build domain is currently suspended by the death breaker.",
                        vec![json!({"death_count": domain["death_count"].as_u64().unwrap_or(0)})],
                        "Read health suspended_domains; inspect build_breaker before attempting a reset."));
                }
            }
            if evidence["database_open_failed"] == true {
                findings.push(condition(
                    "database_open",
                    &key,
                    Severity::Error,
                    1,
                    observed,
                    now,
                    "A hosted root's database open is failed or busy.",
                    vec![],
                    "Read status database runtime state and storage compatibility diagnostics.",
                ));
            } else if evidence["database_open_failed"].as_bool().is_none() {
                findings.push(unknown("database_open", &key, now));
            }
            if let Some(failures) = evidence["lsp_start_failures"].as_object() {
                for (server, count) in failures {
                    if exhausted() {
                        findings.push(root_scan_deadline(unexamined, now));
                        break 'roots;
                    }
                    if let Some(count) = count.as_u64().filter(|n| *n > 0) {
                        let server_key = format!("{key}/{:x}", Sha256::digest(server.as_bytes()));
                        findings.push(condition("lsp_start_failures", &server_key, Severity::Error, count, observed, now,
                            "Language-server starts remain in cached failure or retry backoff.", vec![],
                            "Read LSP status and startup logs; the count is failed server/root entries, not crash attempts."));
                    }
                }
            }
            // Without a count, the root's language servers were in use at this
            // moment. That says nothing about their starts, and the next check
            // a few minutes later counts them.
        }
        // If every root was unmeasured but still inside the grace period, no
        // per-root warning or scan deadline reported the gap.
        if !roots.is_empty() && roots_in_grace == roots.len() {
            findings.push(Finding {
                severity: Severity::Warn,
                count: roots.len() as u64,
                summary: "AFT could not measure health evidence for any root.".to_owned(),
                ..unknown("root_health", "all_roots_unmeasured", now)
            });
        }
    } else {
        findings.push(unknown("root_health", "roots_unmeasured", now));
    }
    findings
}

fn collect_executor(metrics: &Value, now: u64, findings: &mut Vec<Finding>) {
    if metrics["scheduler_busy"] == true {
        findings.push(unknown("executor_liveness", "scheduler_busy", now));
        return;
    }
    for (key, age) in [
        (
            "interactive_queue",
            &metrics["interactive"]["oldest_age_ms"],
        ),
        (
            "maintenance_queue",
            &metrics["maintenance"]["oldest_age_ms"],
        ),
        (
            "maintenance_worker",
            &metrics["running"]["oldest_worker_owned_maintenance_age_ms"],
        ),
    ] {
        if let Some(age) = age.as_u64().filter(|age| *age > LIVENESS_BOUND_MS) {
            findings.push(condition("executor_liveness", key, Severity::Warn, 1, now.saturating_sub(age), now,
                "The oldest executor job exceeds the 60-second diagnostic liveness bound.",
                vec![json!({"age_ms": age, "bound_ms": LIVENESS_BOUND_MS})],
                "Read health dispatch_liveness and dispatch_path; queue ages are standing evidence, not a per-job deadline."));
        }
    }
    if let Some(count) = metrics["phantom_running_maintenance"]
        .as_u64()
        .filter(|n| *n > 0)
    {
        findings.push(condition("executor_liveness", "phantom_maintenance", Severity::Error, count, now, now,
            "Maintenance jobs have no worker or completion owner.", vec![], "Read health dispatch_liveness completion ownership before investigating executor progress."));
    }
}

#[derive(Debug, Deserialize, Serialize)]
struct Findings {
    generated_at_ms: u64,
    window_ms: u64,
    findings: Vec<Finding>,
}

fn bounded_body(mut result: Findings) -> Value {
    result.findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| b.count.cmp(&a.count))
            .then_with(|| a.check.cmp(&b.check))
            .then_with(|| a.key.cmp(&b.key))
    });
    for finding in &mut result.findings {
        finding.samples.truncate(5);
    }
    let mut size = serde_json::to_vec(&json!({"result": &result}))
        .expect("serializable findings")
        .len();
    // Match core's priority: discard samples before discarding diagnoses.
    // Subtract exact JSON lengths so a large evidence set is not re-encoded
    // in full after every removed sample.
    for finding in &mut result.findings {
        while size >= BODY_LIMIT && !finding.samples.is_empty() {
            let sample = finding.samples.pop().expect("nonempty samples");
            size -= serde_json::to_vec(&sample)
                .expect("serializable sample")
                .len()
                + usize::from(!finding.samples.is_empty());
        }
    }
    while size >= BODY_LIMIT {
        let finding = result
            .findings
            .pop()
            .expect("empty reply fits the body bound");
        size -= serde_json::to_vec(&finding)
            .expect("serializable finding")
            .len()
            + usize::from(!result.findings.is_empty());
    }
    json!({"result": result})
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::*;

    #[test]
    fn fleet_health_outage_is_a_live_finding() {
        let mut findings = vec![];
        collect_dependencies(
            std::iter::once(Condition::BusUnreachable(std::time::Duration::from_secs(
                61,
            ))),
            90_000,
            &mut findings,
        );
        let [finding] = findings.as_slice() else {
            panic!("expected one finding, got {findings:?}");
        };
        assert_eq!(finding.check, "bus");
        assert_eq!(finding.key, "bus_unreachable");
        assert_eq!(finding.first_seen_ms, 29_000);
        assert_eq!(finding.severity, Severity::Warn);
    }

    fn healthy_metrics() -> Value {
        json!({"embedding_backend": {"available": true}, "root_details_omitted": 0,
            "cache_unavailable_omitted": 0,
            "roots": [{"project_root": "/private/user/project", "state": "ready",
                "diagnostics_evidence": {"build_breaker_error": null,
                    "database_open_failed": false, "lsp_start_failures": {}}}]})
    }

    fn snapshot(metrics: &Value) -> Vec<Finding> {
        // Finding classification tests use complete evidence. Deadline tests
        // inject exhaustion separately.
        from_health_with_budget(metrics, Some(0), None, 1_000_000, &[], || false)
    }

    #[test]
    fn diagnostics_findings_healthy_snapshot_without_retention_is_empty() {
        let findings = snapshot(&healthy_metrics());
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn diagnostics_findings_healthy_counters_are_empty() {
        let mut findings = vec![];
        collect_executor(
            &json!({"interactive": {"queued": 0}, "maintenance": {"queued": 0}, "running": {}, "phantom_running_maintenance": 0}),
            1_000_000,
            &mut findings,
        );
        collect_cold_waits(Ok((0, 1_000_000)), 1_000_000, &mut findings);
        collect_floor_refusals(Some(Default::default()), 1_000_000, &mut findings);
        assert!(findings.is_empty());
    }

    #[test]
    fn diagnostics_findings_planned_lane_pause_is_information_not_failure() {
        let mut metrics = healthy_metrics();
        metrics["embedding_backend"] = json!({"available": false, "state": "paused", "pause_cause": "lane_paused", "paused_until_ms": 2_000_000});
        let findings = snapshot(&metrics);
        assert!(
            findings.is_empty(),
            "planned pauses are not failures: {findings:?}"
        );
        for backend in [
            json!({"available": false, "state": "backend_unavailable"}),
            json!({"available": false, "state": "paused", "pause_cause": "transient"}),
        ] {
            metrics["embedding_backend"] = backend;
            let findings = snapshot(&metrics);
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].severity, Severity::Error);
        }
    }

    #[test]
    fn diagnostics_findings_seeded_standing_conditions_and_redaction() {
        let mut metrics = healthy_metrics();
        metrics["roots"][0]["suspended_domains"] = json!([{"domain": "semantic", "death_count": 4, "age_s": 5000, "reason": "secret file contents"}]);
        metrics["roots"][0]["diagnostics_evidence"]["database_open_failed"] = json!(true);
        metrics["roots"][0]["diagnostics_evidence"]["lsp_start_failures"] =
            json!({"custom/private-server": 3});
        metrics["roots"][0]["cache_unavailable_reason"] = json!("storage_requires_newer_reader");
        metrics["embedding_backend"] = json!({"available": false, "since_ms": 10, "last_error": "https://user:secret@host/private"});
        let findings = snapshot(&metrics);
        for check in [
            "build_breaker",
            "database_open",
            "lsp_start_failures",
            "storage_open",
            "semantic_backend",
        ] {
            assert!(findings.iter().any(|f| f.check == check), "missing {check}");
        }
        assert_eq!(
            findings
                .iter()
                .find(|f| f.check == "lsp_start_failures")
                .unwrap()
                .count,
            3
        );
        let body = bounded_body(Findings {
            generated_at_ms: 1_000_000,
            window_ms: 60_000,
            findings,
        });
        let text = serde_json::to_string(&body).unwrap();
        for sensitive in [
            "/private/user/project",
            "custom/private-server",
            "secret",
            "https://",
        ] {
            assert!(!text.contains(sensitive), "leaked {sensitive}");
        }
        assert_eq!(
            body["result"]["findings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["check"] == "semantic_backend")
                .unwrap()["first_seen_ms"],
            10
        );
    }

    #[test]
    fn diagnostics_findings_seeded_executor_cold_and_floor_conditions() {
        let mut findings = vec![];
        collect_executor(
            &json!({"interactive": {"oldest_age_ms": 60_001},
            "maintenance": {"oldest_age_ms": 70_000},
            "running": {"oldest_worker_owned_maintenance_age_ms": 80_000},
            "phantom_running_maintenance": 2}),
            1_000_000,
            &mut findings,
        );
        assert_eq!(findings.len(), 4);
        collect_cold_waits(Ok((7, 100)), 1_000_000, &mut findings);
        collect_floor_refusals(
            Some(std::collections::BTreeMap::from([(
                "aft_db/requires_newer_reader".to_owned(),
                2,
            )])),
            1_000_000,
            &mut findings,
        );
        let cold = findings
            .iter()
            .find(|f| f.check == "cold_build_slot_waits")
            .unwrap();
        assert_eq!((cold.count, cold.first_seen_ms), (7, 100));
        assert_eq!(
            findings
                .iter()
                .find(|f| f.check == "storage_reader_floor")
                .unwrap()
                .count,
            2
        );
        let mut boundary = vec![];
        collect_executor(
            &json!({"interactive": {"oldest_age_ms": 60_000}, "maintenance": {}, "running": {}}),
            1_000_000,
            &mut boundary,
        );
        assert!(boundary.is_empty());
    }

    #[test]
    fn diagnostics_findings_unknown_is_error_not_healthy() {
        let metrics = healthy_metrics();
        for (age, reason) in [
            (None, None),
            (Some(FINDINGS_SNAPSHOT_MAX_AGE_MS + 1), None),
            (Some(0), Some("cache_contended")),
        ] {
            let findings = from_health(&metrics, age, reason, 1_000_000, &[]);
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].severity, Severity::Error);
        }
        let mut metrics = metrics;
        metrics["roots"][0]["diagnostics_evidence"]["build_breaker_error"] =
            json!("breaker_read_failed");
        metrics["root_details_omitted"] = json!(9);
        let mut findings = snapshot(&metrics);
        collect_cold_waits(Err("limiter_busy_or_poisoned"), 1_000_000, &mut findings);
        collect_floor_refusals(None, 1_000_000, &mut findings);
        collect_executor(&json!({"scheduler_busy": true}), 1_000_000, &mut findings);
        assert_eq!(findings.len(), 5);
        assert!(findings
            .iter()
            .all(|f| f.severity == Severity::Error && f.key.contains("unavailable")));
    }

    #[test]
    fn diagnostics_findings_language_servers_in_use_are_no_finding() {
        let mut metrics = healthy_metrics();
        metrics["roots"][0]["diagnostics_evidence"]["lsp_start_failures"] = Value::Null;
        let findings = snapshot(&metrics);
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn diagnostics_findings_unmeasured_backend_is_unknown() {
        let mut metrics = healthy_metrics();
        metrics["embedding_backend"]["available"] = Value::Null;
        let findings = snapshot(&metrics);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].check, "semantic_backend");
        assert_eq!(findings[0].severity, Severity::Error);
        assert_eq!(findings[0].samples[0]["reason"], "backend_state_unmeasured");
        assert_eq!(
            findings[0].summary,
            "AFT could not determine this check from its recorded evidence."
        );
    }

    #[test]
    fn diagnostics_findings_briefly_busy_root_does_not_warn() {
        let mut metrics = healthy_metrics();
        let mut busy = metrics["roots"][0].clone();
        busy["project_root"] = json!("/private/busy");
        busy["state"] = json!("busy");
        busy["diagnostics_unavailable_elapsed_ms"] = json!(599_999);
        metrics["roots"].as_array_mut().unwrap().push(busy);
        // The age of a cached observation does not add to the measured outage.
        let findings =
            from_health_with_budget(&metrics, Some(1_000), None, 1_000_000, &[], || false);
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn diagnostics_findings_persistently_busy_root_warns_with_observed_duration() {
        let mut metrics = healthy_metrics();
        let root = &mut metrics["roots"][0];
        root["state"] = json!("busy");
        root["diagnostics_unavailable_elapsed_ms"] = json!(601_000);
        let expected_key = format!("unavailable/{}/busy_or_unhosted", root_key(root));
        let findings =
            from_health_with_budget(&metrics, Some(1_000), None, 1_000_000, &[], || false);
        let [finding] = findings.as_slice() else {
            panic!("expected one finding, got {findings:?}");
        };
        assert_eq!(
            (finding.check.as_str(), finding.key.as_str()),
            ("root_health", expected_key.as_str())
        );
        assert_eq!(finding.severity, Severity::Warn);
        assert_eq!(finding.first_seen_ms, 398_000);
        assert_eq!(finding.samples[0]["elapsed_ms"], 601_000);
        assert!(finding.summary.contains("601 seconds"), "{finding:?}");
    }

    #[test]
    fn diagnostics_findings_missing_evidence_uses_same_grace_as_busy() {
        let mut metrics = healthy_metrics();
        // A standing root without an actor can still have a ready state row.
        let unhosted = json!({"project_root": "/private/unhosted", "state": "ready",
            "diagnostics_unavailable_elapsed_ms": 1_000});
        metrics["roots"].as_array_mut().unwrap().push(unhosted);
        assert!(snapshot(&metrics).is_empty());

        metrics["roots"][1]["diagnostics_unavailable_elapsed_ms"] = json!(600_000);
        let findings = snapshot(&metrics);
        let [finding] = findings.as_slice() else {
            panic!("expected one finding, got {findings:?}");
        };
        assert_eq!(finding.check, "root_health");
        assert_eq!(finding.severity, Severity::Warn);
        assert_eq!(finding.samples[0]["reason"], "unhosted");
        assert_eq!(finding.samples[0]["elapsed_ms"], 600_000);
    }

    #[test]
    fn diagnostics_findings_wholly_unmeasured_fleet_still_warns() {
        let mut metrics = healthy_metrics();
        metrics["roots"][0]["state"] = json!("busy");
        let findings = snapshot(&metrics);
        let [finding] = findings.as_slice() else {
            panic!("expected one finding, got {findings:?}");
        };
        assert_eq!(finding.key, "unavailable/all_roots_unmeasured");
        assert_eq!(finding.severity, Severity::Warn);

        metrics["roots"] = json!([]);
        assert!(snapshot(&metrics).is_empty());
        metrics["roots"] = Value::Null;
        let findings = snapshot(&metrics);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].key, "unavailable/roots_unmeasured");
        assert_eq!(findings[0].severity, Severity::Error);
    }

    #[test]
    fn diagnostics_findings_root_deadline_keeps_failures_from_examined_roots() {
        let mut metrics = healthy_metrics();
        let root = metrics["roots"][0].clone();
        metrics["roots"] = json!((0..200)
            .map(|index| {
                let mut root = root.clone();
                root["project_root"] = json!(format!("/private/root-{index:03}"));
                root
            })
            .collect::<Vec<_>>());
        metrics["roots"][0]["diagnostics_evidence"]["database_open_failed"] = json!(true);
        let mut calls = 0;
        let findings = from_health_with_budget(&metrics, Some(0), None, 1_000_000, &[], || {
            calls += 1;
            calls > 1
        });
        assert_eq!(calls, 2);
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].check, "database_open");
        assert_eq!(findings[0].key, root_key(&metrics["roots"][0]));
        assert_eq!(findings[0].severity, Severity::Error);
        assert_eq!(findings[1].key, "unavailable/root_scan_deadline");
        assert_eq!(findings[1].severity, Severity::Warn);
        assert_eq!(findings[1].count, 199);
        assert_eq!(
            findings[1].summary,
            "AFT could not determine this check from its recorded evidence."
        );
        assert!(!serde_json::to_string(&findings)
            .unwrap()
            .contains("/private/"));
    }

    #[test]
    fn diagnostics_findings_nested_deadlines_count_the_interrupted_root() {
        for (field, entries) in [
            ("suspended_domains", json!([{"domain": "custom"}])),
            (
                "diagnostics_evidence",
                json!({"database_open_failed": false, "lsp_start_failures": {"custom": 1}}),
            ),
        ] {
            let mut metrics = healthy_metrics();
            let second = metrics["roots"][0].clone();
            metrics["roots"][0][field] = entries;
            metrics["roots"].as_array_mut().unwrap().push(second);
            let mut calls = 0;
            let findings = from_health_with_budget(&metrics, Some(0), None, 1_000_000, &[], || {
                calls += 1;
                calls > 1
            });
            assert_eq!(calls, 2);
            assert_eq!(findings.len(), 1);
            assert_eq!(findings[0].key, "unavailable/root_scan_deadline");
            assert_eq!(findings[0].severity, Severity::Warn);
            assert_eq!(findings[0].count, 2);
        }
    }

    fn scope(kind: ScopeKind) -> ScopeStamp {
        let mut stamp = ScopeStamp::new(
            subc_protocol::Principal::Reserved {
                module_id: "prefrontal-core".to_owned(),
            },
            "test-scope",
            1,
            kind,
        );
        stamp.owner_authorized = true;
        stamp.attributes.agent_id = Some("alf".to_owned());
        stamp
    }

    #[test]
    fn diagnostics_findings_head_and_daemon_flow_admission() {
        assert!(admit(Some(&scope(ScopeKind::Head)), 100).is_ok());
        let mut flow = scope(ScopeKind::Ephemeral);
        flow.attributes.agent_id = None;
        flow.attributes.flow_id = Some("fleet-self-diagnosis".to_owned());
        assert!(admit(Some(&flow), 100).is_ok());
        flow.owner_authorized = false;
        assert!(admit(Some(&flow), 100).is_err());
        flow.owner_authorized = true;
        flow.expires_at_ms = Some(100);
        assert!(admit(Some(&flow), 100).is_err());
        assert!(admit(None, 100).is_err());
        assert!(admit(Some(&scope(ScopeKind::Worker)), 100).is_err());
        assert!(admit(Some(&scope(ScopeKind::Ephemeral)), 100).is_err());
        let mut run = scope(ScopeKind::Head);
        run.attributes.run_id = Some("worker-run".to_owned());
        assert!(admit(Some(&run), 100).is_err());
    }

    #[tokio::test]
    async fn diagnostics_findings_worker_route_refuses_forged_flow_params() {
        let (writer, mut replies) = tokio::sync::mpsc::channel(2);
        let envelope =
            json!({"method": OPERATION, "params": {"flow_id": "fake", "owner_authorized": true}});
        let frame = super::super::Frame::build(
            super::super::FrameType::Request,
            super::super::control_flags(),
            41,
            1,
            7,
            serde_json::to_vec(&envelope).unwrap(),
        )
        .unwrap();
        dispatch(
            &writer,
            &super::super::DispatchPathMetrics::new(),
            &frame,
            Some(&scope(ScopeKind::Worker)),
            &envelope,
            &super::super::HealthRollupCache::new(),
            &crate::context::Executor::new(),
        )
        .await
        .unwrap();
        let answer = replies.recv().await.unwrap();
        assert_eq!(answer.header.ty, super::super::FrameType::Error);
        assert_eq!(answer.header.corr, 7);
        let body: Value = serde_json::from_slice(&answer.body).unwrap();
        assert_eq!(body["code"], "permission_denied");
    }

    #[test]
    fn diagnostics_findings_manifest_declares_flow_query_not_tool() {
        let manifest = super::super::manifest::build_manifest();
        manifest.validate_flow_operations().unwrap();
        assert_eq!(manifest.flow_operations.as_ref().unwrap(), &[OPERATION]);
        let manifest = serde_json::to_value(manifest).unwrap();
        assert!(manifest["capabilities"]["provides"]
            .as_array()
            .unwrap()
            .iter()
            .any(|capability| capability == subc_protocol::scope::FLOW_SCOPES_CAPABILITY));
        let providers = manifest["provides"].as_array().unwrap();
        assert!(providers
            .iter()
            .any(|p| p["operations"].as_array().is_some_and(|ops| ops
                .iter()
                .any(|op| op["name"] == OPERATION && op["kind"] == "query"))));
        assert!(!providers.iter().any(|p| p["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["name"] == OPERATION))));
    }

    #[test]
    fn flow_management_requests_keep_bind_admission_and_recheck_authority() {
        let mut identity = ManagementIdentity {
            admission: ManagementAdmission::FlowOnly,
            ..Default::default()
        };
        let forged = json!({"op": "memory.census", "scope": {"kind": "head"}});
        assert_eq!(
            admit_management_flow_request(&identity, Some(&forged))
                .unwrap_err()
                .code,
            "flow_scope_not_supported"
        );
        let findings = json!({"method": OPERATION});
        let mut flow = scope(ScopeKind::Ephemeral);
        flow.attributes.flow_id = Some("alf-self-diagnosis".into());
        for stamp in [
            None,
            Some({
                let mut expired = flow.clone();
                expired.expires_at_ms = Some(1);
                expired
            }),
            Some({
                flow.owner_authorized = false;
                flow
            }),
        ] {
            identity.scope = stamp;
            assert_eq!(
                admit_management_flow_request(&identity, Some(&findings))
                    .unwrap_err()
                    .code,
                "permission_denied"
            );
        }
    }

    async fn receive(daemon: &mut tokio::io::DuplexStream, channel: u16, corr: u64) -> Frame {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let frame = read_frame(daemon).await.unwrap().unwrap();
                if frame.header.channel == channel && frame.header.corr == corr {
                    return frame;
                }
            }
        })
        .await
        .expect("flow route response timed out")
    }

    async fn request(
        daemon: &mut tokio::io::DuplexStream,
        channel: u16,
        corr: u64,
        body: Value,
    ) -> Frame {
        let frame = Frame::build(
            FrameType::Request,
            control_flags(),
            channel,
            u32::from(channel != 0),
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap();
        write_frame(daemon, &frame).await.unwrap();
        receive(daemon, channel, corr).await
    }

    async fn start_flow_module(
        dir: &Path,
        app: Arc<App>,
        executor: Arc<Executor>,
    ) -> (
        tokio::io::DuplexStream,
        std::thread::JoinHandle<Result<ModuleLoopExit, SubcError>>,
    ) {
        // Module startup opens shared storage for the GitHub speech service before
        // any route binds. Keep it outside the project whose setup we forbid.
        let storage = dir.join("module-storage");
        let (mut daemon, module) = tokio::io::duplex(64 * 1024);
        let module_thread = crate::subc::task_scope_runtime::spawn_module_loop(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (read, write) = tokio::io::split(module);
            runtime.block_on(run_module_loop(
                read,
                write,
                &storage.join("absent-connection.json"),
                app,
                executor,
                |_, _| panic!("flow scope must not execute commands"),
                None,
                false,
                usize::MAX,
                None,
                &storage,
                QuiescedLsp::ReapInBackground,
                None,
                None,
                None,
            ))
        });
        assert_eq!(
            receive(&mut daemon, 0, HELLO_CORR).await.header.ty,
            FrameType::Hello
        );
        write_frame(
            &mut daemon,
            &Frame::build(
                FrameType::HelloAck,
                control_flags(),
                0,
                0,
                HELLO_CORR,
                b"{}".to_vec(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        (daemon, module_thread)
    }

    fn flow_bind(
        root: &Path,
        channel: u16,
        principal: Option<Principal>,
        scope: Option<ScopeStamp>,
    ) -> Value {
        let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
            route_channel: channel,
            epoch: 1,
            target: RouteTarget::ManagementSurface {
                module_id: "aft".into(),
            },
            identity: subc_protocol::BindIdentity::new("basal", "flow-diagnostics"),
            principal,
            consumer_capabilities: None,
            admission_facts: Default::default(),
            scope,
            role_versions: None,
            call_mode: Some(subc_protocol::call_mode::CallMode::Flow),
        })
        .unwrap();
        bind["identity"]["project_root"] = json!(root);
        bind
    }

    async fn basal_head_flow_request(body: Value) -> Frame {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("no-project-setup");
        let (mut daemon, module_thread) =
            start_flow_module(dir.path(), crate::test_app(), Arc::new(Executor::new())).await;
        let mut stamp = scope(ScopeKind::Head);
        stamp.scope_ref = "flow:module-self-diagnosis".into();
        stamp.attributes.agent_id = Some("aft".into());
        stamp.attributes.flow_id = Some("module-self-diagnosis_a7105886a8bd272e".into());
        stamp.attributes.flow_version = Some(1);
        let basal = Some(Principal::Reserved {
            module_id: "basal".into(),
        });
        let ack = request(&mut daemon, 0, 41, flow_bind(&root, 41, basal, Some(stamp))).await;
        assert_eq!(ack.header.ty, FrameType::Response, "{ack:?}");
        assert!(matches!(
            serde_json::from_slice::<ModuleControlResponse>(&ack.body).unwrap(),
            ModuleControlResponse::RouteBindAck {}
        ));
        let answer = request(&mut daemon, 41, 42, body).await;
        drop(daemon);
        module_thread.join().unwrap().unwrap();
        assert!(!root.exists(), "a flow must not initialize project storage");
        answer
    }

    #[tokio::test]
    async fn basal_head_flow_route_serves_diagnostics_findings() {
        let answer = basal_head_flow_request(json!({"method": OPERATION, "params": {}})).await;
        assert_eq!(answer.header.ty, FrameType::Response, "{answer:?}");
        let body: Value = serde_json::from_slice(&answer.body).unwrap();
        assert!(body["result"]["findings"].is_array(), "{body}");
    }

    #[tokio::test]
    async fn basal_head_flow_route_refuses_non_flow_operation() {
        let answer =
            basal_head_flow_request(json!({"method": "memory.census", "params": {}})).await;
        assert_eq!(answer.header.ty, FrameType::Error, "{answer:?}");
        let error: ErrorBody = serde_json::from_slice(&answer.body).unwrap();
        assert_eq!(error.code, "flow_scope_not_supported");
        assert_eq!(
            error.message,
            "a flow may call only diagnostics.findings on an AFT management route"
        );
    }

    #[tokio::test]
    async fn flow_scoped_route_serves_only_diagnostics_findings() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("no-project-setup");
        let app = crate::test_app();
        let executor = Arc::new(Executor::new());
        let (mut daemon, module_thread) =
            start_flow_module(dir.path(), app.clone(), executor.clone()).await;
        assert!(
            !root.exists(),
            "module startup must not initialize a project"
        );

        let mut flow = scope(ScopeKind::Ephemeral);
        flow.scope_ref = "flow:alf-self-diagnosis".into();
        flow.attributes.flow_id = Some("alf-self-diagnosis".into());
        let basal = Some(Principal::Reserved {
            module_id: "basal".into(),
        });
        assert_eq!(trust_for_bind("basal", &basal), BindTrust::Untrusted);
        let bind = |channel, principal, scope| flow_bind(&root, channel, principal, scope);

        let mut invalid_scopes = vec![Some(scope(ScopeKind::Head))];
        for mutation in [
            |s: &mut ScopeStamp| s.owner_authorized = false,
            |s: &mut ScopeStamp| s.attributes.flow_id = Some(String::new()),
            |s: &mut ScopeStamp| s.scope_epoch = 0,
            |s: &mut ScopeStamp| s.expires_at_ms = Some(1),
            |s: &mut ScopeStamp| s.kind = ScopeKind::Worker,
            |s: &mut ScopeStamp| s.attributes.run_id = Some("worker-run".into()),
            |s: &mut ScopeStamp| s.attributes.on_behalf_of_agent = Some("alf".into()),
        ] {
            let mut invalid = flow.clone();
            mutation(&mut invalid);
            invalid_scopes.push(Some(invalid));
        }
        for (index, stamp) in invalid_scopes.into_iter().enumerate() {
            let channel = 50 + index as u16;
            let head_read = stamp
                .as_ref()
                .is_some_and(|stamp| stamp.kind == ScopeKind::Head);
            let answer = request(
                &mut daemon,
                0,
                u64::from(channel),
                serde_json::to_value(bind(channel, basal.clone(), stamp)).unwrap(),
            )
            .await;
            assert_eq!(answer.header.ty, FrameType::Error, "{answer:?}");
            let error: ErrorBody = serde_json::from_slice(&answer.body).unwrap();
            if head_read {
                assert_eq!(error.code, "file_read_exact_route_not_admitted");
            } else {
                assert_eq!(error.code, "route_refused");
                assert_eq!(
                    error.message,
                    "AFT management routes require a first-party principal"
                );
            }
            assert_eq!(error.detail, None);
            assert!(!root.exists(), "refused bind must not initialize storage");
            assert_eq!(executor.actor_count(), 0);
            assert_eq!(app.watcher_count(), 0);
        }

        // Without a scope the module gets a route for shell.scan alone.
        let ack = request(
            &mut daemon,
            0,
            49,
            serde_json::to_value(bind(49, basal.clone(), None)).unwrap(),
        )
        .await;
        assert_eq!(ack.header.ty, FrameType::Response, "{ack:?}");
        let refused = request(
            &mut daemon,
            49,
            48,
            json!({"method": OPERATION, "params": {}}),
        )
        .await;
        assert_eq!(refused.header.ty, FrameType::Error, "{refused:?}");
        let refused: ErrorBody = serde_json::from_slice(&refused.body).unwrap();
        assert_eq!(refused.code, "route_not_admitted");
        assert!(!root.exists());

        let mut flow_read = flow.clone();
        flow_read.scope_ref = "flow-read/call".into();
        let answer = request(
            &mut daemon,
            0,
            60,
            serde_json::to_value(bind(60, basal.clone(), Some(flow_read.clone()))).unwrap(),
        )
        .await;
        assert_eq!(answer.header.ty, FrameType::Error, "{answer:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&answer.body).unwrap(),
            serde_json::to_value(flow_read::admit_management(Some(&flow_read)).unwrap_err())
                .unwrap(),
        );

        let ack = request(
            &mut daemon,
            0,
            41,
            serde_json::to_value(bind(41, basal.clone(), Some(flow.clone()))).unwrap(),
        )
        .await;
        assert_eq!(ack.header.ty, FrameType::Response, "{ack:?}");
        assert!(matches!(
            serde_json::from_slice::<ModuleControlResponse>(&ack.body).unwrap(),
            ModuleControlResponse::RouteBindAck {}
        ));
        assert!(
            !root.exists(),
            "flow bind must not initialize project storage"
        );

        let findings = request(
            &mut daemon,
            41,
            42,
            json!({"method": OPERATION, "params": {}}),
        )
        .await;
        assert_eq!(findings.header.ty, FrameType::Response, "{findings:?}");
        let findings: Value = serde_json::from_slice(&findings.body).unwrap();
        assert!(findings["result"]["findings"].is_array(), "{findings}");
        assert!(findings["result"]["generated_at_ms"].is_u64(), "{findings}");
        assert_eq!(findings["result"]["window_ms"], DEFAULT_WINDOW_MS);
        assert!(
            !root.exists(),
            "diagnostics.findings must not initialize project storage"
        );

        // Include provider reads and unknown operations: none may fall through
        // to a database read or a general tool just because it lacks a method.
        let mut refused_requests = vec![
            json!({"method": "health", "params": {}}),
            json!({"op": "health"}),
            json!({"method": "configure", "params": {"project_root": root}}),
            json!({"op": "configure", "project_root": root}),
            json!({"method": "memory.census", "params": {}}),
            json!({"method": "writes.census", "params": {}}),
            json!({"method": "backups.purge", "params": {}}),
            json!({"op": "tool.call", "name": "read", "arguments": {"path": "secret"}}),
            json!({"name": "read", "arguments": {"path": "secret"}}),
            json!({"op": "tool.list"}),
            json!({"method": "configure", "op": OPERATION}),
            json!({"op": "memory.census", "scope": {"kind": "head"}}),
            json!({"method": "unknown.operation"}),
            Value::Null,
        ];
        let manifest = serde_json::to_value(manifest::build_manifest()).unwrap();
        for provider in manifest["provides"].as_array().unwrap() {
            if let Some(operations) = provider["operations"].as_array() {
                for operation in operations {
                    if operation["name"] != OPERATION {
                        refused_requests.push(json!({"op": operation["name"], "params": {}}));
                    }
                }
            }
        }
        for body in refused_requests {
            let answer = request(&mut daemon, 41, 43, body).await;
            assert_eq!(answer.header.ty, FrameType::Error, "{answer:?}");
            let error: ErrorBody = serde_json::from_slice(&answer.body).unwrap();
            assert_eq!(error.code, "flow_scope_not_supported");
            assert_eq!(
                error.message,
                "a flow may call only diagnostics.findings on an AFT management route"
            );
            assert!(
                !root.exists(),
                "refused flow request must not initialize project storage"
            );
            assert_eq!(executor.actor_count(), 0);
            assert_eq!(app.watcher_count(), 0);
        }

        // Authority comes from the daemon stamp, not a local owner/carrier list.
        let mut other_owner = flow.clone();
        other_owner.owner = Principal::Reserved {
            module_id: "another-scope-authority".into(),
        };
        let ack = request(
            &mut daemon,
            0,
            61,
            serde_json::to_value(bind(61, Some(Principal::Unverified), Some(other_owner))).unwrap(),
        )
        .await;
        assert_eq!(ack.header.ty, FrameType::Response, "{ack:?}");
        let findings = request(&mut daemon, 61, 62, json!({"op": OPERATION})).await;
        assert_eq!(findings.header.ty, FrameType::Response, "{findings:?}");

        // Unscoped first-party management still serves the census; heads can
        // still read findings with or without a flow identity of their own.
        for (channel, stamp) in [
            (70, None),
            (71, Some(scope(ScopeKind::Head))),
            (
                72,
                Some({
                    let mut head = flow.clone();
                    head.kind = ScopeKind::Head;
                    head
                }),
            ),
        ] {
            let ack = request(
                &mut daemon,
                0,
                u64::from(channel),
                serde_json::to_value(bind(channel, Some(Principal::Direct), stamp)).unwrap(),
            )
            .await;
            assert_eq!(ack.header.ty, FrameType::Response, "{ack:?}");
            let body = if channel == 70 {
                json!({"op": "memory.census"})
            } else {
                json!({"method": OPERATION})
            };
            let answer = request(&mut daemon, channel, 73, body).await;
            assert_eq!(answer.header.ty, FrameType::Response, "{answer:?}");
            let body: Value = serde_json::from_slice(&answer.body).unwrap();
            if channel == 70 {
                assert_eq!(body["op"], "memory.census");
                assert_eq!(body["status"], "ok");
                assert!(body["data"]["process"].is_object(), "{body}");
            } else {
                assert!(body["result"]["findings"].is_array(), "{body}");
            }
        }

        // Flow-scoped tool-provider binds follow the call-mode contract
        // (reads served, writes refused), covered in scope_revocation_test.
        drop(daemon);
        module_thread.join().unwrap().unwrap();
        assert!(
            !root.exists(),
            "flow admission must not initialize a project or database"
        );
        assert_eq!(executor.actor_count(), 0);
        assert_eq!(app.watcher_count(), 0);
    }

    #[test]
    fn diagnostics_findings_serving_replies_match_vector_shape_and_windows() {
        let cache = super::super::HealthRollupCache::new();
        let executor = crate::context::Executor::new();
        let head = scope(ScopeKind::Head);
        let mut flow = scope(ScopeKind::Ephemeral);
        flow.attributes.agent_id = None;
        flow.attributes.flow_id = Some("fleet-self-diagnosis".to_owned());
        for stamp in [&head, &flow] {
            for (bytes, expected_window) in
                VECTORS[..3]
                    .iter()
                    .zip([DEFAULT_WINDOW_MS, 60_000, MAX_WINDOW_MS])
            {
                let request = serde_json::from_str(bytes).unwrap();
                let body = reply(Some(stamp), &request, &cache, &executor).unwrap();
                let result: Findings = serde_json::from_value(body["result"].clone()).unwrap();
                assert_eq!(result.window_ms, expected_window);
                assert!(result.generated_at_ms > 1_000_000_000_000);
                assert!(result
                    .findings
                    .iter()
                    .all(|f| f.count > 0 && f.samples.len() <= 5));
                assert!(
                    result.findings.iter().any(|f| f.check == "health_snapshot"),
                    "an unmeasured cache is not healthy"
                );
            }
        }
    }

    const VECTORS: [&str; 6] = [
        include_str!("../../../aft/tests/fixtures/diagnostics-findings-v1/request-empty.json"),
        include_str!("../../../aft/tests/fixtures/diagnostics-findings-v1/request-window.json"),
        include_str!("../../../aft/tests/fixtures/diagnostics-findings-v1/request-max-window.json"),
        include_str!("../../../aft/tests/fixtures/diagnostics-findings-v1/reply-healthy.json"),
        include_str!(
            "../../../aft/tests/fixtures/diagnostics-findings-v1/reply-core-findings.json"
        ),
        include_str!(
            "../../../aft/tests/fixtures/diagnostics-findings-v1/reply-routing-findings.json"
        ),
    ];

    #[test]
    fn diagnostics_findings_vectors_preserve_pinned_bytes() {
        let provenance =
            include_str!("../../../aft/tests/fixtures/diagnostics-findings-v1/PROVENANCE.md");
        for (name, bytes) in [
            ("request-empty.json", VECTORS[0]),
            ("request-window.json", VECTORS[1]),
            ("request-max-window.json", VECTORS[2]),
            ("reply-healthy.json", VECTORS[3]),
            ("reply-core-findings.json", VECTORS[4]),
            ("reply-routing-findings.json", VECTORS[5]),
            (
                "README.md",
                include_str!("../../../aft/tests/fixtures/diagnostics-findings-v1/README.md"),
            ),
        ] {
            let digest = format!("{:x}", Sha256::digest(bytes.as_bytes()));
            assert!(
                provenance.contains(&format!("| `{name}` | `{digest}` |")),
                "digest mismatch for {name}"
            );
        }
    }

    #[test]
    fn diagnostics_findings_vector_conformance() {
        for (vector, expected) in
            VECTORS[..3]
                .iter()
                .zip([DEFAULT_WINDOW_MS, 60_000, MAX_WINDOW_MS])
        {
            let request: Value = serde_json::from_str(vector).unwrap();
            assert_eq!(request["method"], "diagnostics.findings");
            assert_eq!(window_ms(&request["params"]).unwrap(), expected);
        }
        for vector in &VECTORS[3..] {
            let body: Value = serde_json::from_str(vector).unwrap();
            let reply: Findings = serde_json::from_value(body["result"].clone()).unwrap();
            assert_eq!(reply.window_ms, DEFAULT_WINDOW_MS);
            for finding in &reply.findings {
                assert!(finding.count > 0);
                assert!(finding.samples.len() <= 5);
                assert!(finding.samples.iter().all(Value::is_object));
                assert!(finding.first_seen_ms <= finding.last_seen_ms);
            }
            let serialized = bounded_body(reply);
            assert!(serde_json::to_vec(&serialized).unwrap().len() < BODY_LIMIT);
            // Routing's legacy spelling is accepted, but never emitted by AFT.
            assert!(serialized["result"]["findings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|f| f["severity"] != "warning"));
        }
        let healthy: Value = serde_json::from_str(VECTORS[3]).unwrap();
        assert_eq!(
            bounded_body(Findings {
                generated_at_ms: healthy["result"]["generated_at_ms"].as_u64().unwrap(),
                window_ms: DEFAULT_WINDOW_MS,
                findings: vec![],
            }),
            healthy
        );
    }

    #[test]
    fn diagnostics_findings_window_validation() {
        for params in [Value::Null, json!({}), json!({"window_ms": null})] {
            assert_eq!(window_ms(&params).unwrap(), DEFAULT_WINDOW_MS);
        }
        for window in [1, MAX_WINDOW_MS] {
            assert_eq!(window_ms(&json!({"window_ms": window})).unwrap(), window);
        }
        for params in [
            json!({"window_ms": 0}),
            json!({"window_ms": MAX_WINDOW_MS + 1}),
            json!({"window_ms": -1}),
            json!({"window_ms": 1.5}),
            json!({"window_ms": "1"}),
            json!({"window_ms": true}),
            json!([]),
            json!(42),
        ] {
            assert!(window_ms(&params).is_err(), "accepted {params}");
        }
    }

    fn finding(check: &str, severity: Severity, count: u64) -> Finding {
        Finding {
            check: check.to_owned(),
            key: check.to_owned(),
            severity,
            count,
            first_seen_ms: 1,
            last_seen_ms: 2,
            summary: "Seeded condition.".to_owned(),
            samples: vec![json!({"code": "seeded"})],
            hint: "Read health.".to_owned(),
        }
    }

    #[test]
    fn diagnostics_findings_order_and_body_cap_preserve_counts() {
        let body = bounded_body(Findings {
            generated_at_ms: 3,
            window_ms: 1,
            findings: vec![
                finding("z", Severity::Warn, 10),
                finding("b", Severity::Error, 2),
                finding("a", Severity::Error, 2),
                finding("c", Severity::Error, 3),
            ],
        });
        let names: Vec<_> = body["result"]["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["check"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["c", "a", "b", "z"]);

        let mut findings = vec![];
        for index in 0..400 {
            let mut f = finding(&format!("condition_{index:04}"), Severity::Warn, 77);
            f.summary = "bounded text ".repeat(50);
            f.samples = vec![json!({"detail": "x".repeat(4000)}); 7];
            findings.push(f);
        }
        let body = bounded_body(Findings {
            generated_at_ms: 3,
            window_ms: 1,
            findings,
        });
        assert!(serde_json::to_vec(&body).unwrap().len() < BODY_LIMIT);
        let kept = body["result"]["findings"].as_array().unwrap();
        assert!(!kept.is_empty() && kept.len() < 400);
        assert!(kept
            .iter()
            .all(|f| f["count"] == 77 && f["samples"] == json!([])));
        assert_eq!(kept[0]["check"], "condition_0000");
    }

    #[test]
    fn diagnostics_findings_trims_samples_from_most_severe_before_tail_findings() {
        let mut error = finding("error", Severity::Error, 9);
        error.samples = vec![json!({"detail": "ü".repeat(7000)}); 5];
        let warn = finding("warn", Severity::Warn, 10);
        let body = bounded_body(Findings {
            generated_at_ms: 3,
            window_ms: 1,
            findings: vec![warn, error],
        });
        let findings = body["result"]["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0]["samples"].as_array().unwrap().len(), 4);
        assert_eq!(findings[1]["samples"].as_array().unwrap().len(), 1);
        assert_eq!(findings[0]["count"], 9);
        assert!(serde_json::to_vec(&body).unwrap().len() < BODY_LIMIT);

        let mut small = finding("small", Severity::Warn, 20);
        small.samples = vec![json!({"index": 1}); 7];
        let body = bounded_body(Findings {
            generated_at_ms: 3,
            window_ms: 1,
            findings: vec![small],
        });
        assert_eq!(
            body["result"]["findings"][0]["samples"]
                .as_array()
                .unwrap()
                .len(),
            5
        );
        assert_eq!(body["result"]["findings"][0]["count"], 20);
    }
}
