use super::*;
use crate::inspect::diagnostics_category::{InspectDiagnosticBatches, ScopedCoverageCandidates};
use crate::inspect::diagnostics_host::DiagnosticsHost;
use crate::lsp::manager::{start_inspect_server_ordered, InspectCapacity, ServerAttemptResult};

#[derive(Default)]
pub(super) struct PreparedInspectLsp {
    pub(super) outcomes: ApplicableServerStartOutcomes,
    pub(super) gaps: Vec<(ServerKey, InspectProducerWaitGap)>,
    pub(super) rust_checks: Vec<InspectRustCheck>,
}

pub(super) fn collect_inspect_lsp(
    req: &RawRequest,
    ctx: &AppContext,
    snapshot: &InspectSnapshot,
    scope: &ParsedScope,
    applicability: &ApplicableServerSnapshot,
    reuse_slots: bool,
    phase_log: &InspectPhaseLog,
    deadline: InspectRequestDeadline,
) -> Result<(PreparedInspectLsp, Option<JobOutcome>), InspectTerminal> {
    let scope_roots = scope.roots.as_slice();
    let diagnostics_requested = scope_roots.is_empty() || diagnostics_selected(req);
    let include_tests = include_inspect_tests(req);
    if crate::lsp::server_start::refused() {
        // This caller gets the reports that are stored already. Asking a
        // server for more would start it or open files in it.
        let failures = applicability
            .server_keys
            .iter()
            .map(|server_key| ApplicableServerFailure {
                server_key: server_key.clone(),
                result: ServerAttemptResult::NotStarted {
                    reason: crate::lsp::server_start::NOT_FOR_THIS_CALLER_REASON.into(),
                },
            })
            .collect();
        let mut prepared = PreparedInspectLsp::default();
        prepared.outcomes.failures = failures;
        return Ok((prepared, None));
    }
    let mut pending = applicability.server_keys.clone();
    let mut protected = pending.iter().cloned().collect();
    let mut previous_outcomes = ApplicableServerStartOutcomes::default();
    let mut retained: Option<(Option<ScopedCoverageCandidates>, InspectDiagnosticBatches)> = None;
    loop {
        let capacity = reuse_slots.then_some(InspectCapacity {
            files: applicability.inspect_file_counts(),
            protected: &protected,
        });
        let mut prepared = prepare_inspect_lsp_batch(
            ctx,
            applicability,
            &pending,
            capacity.as_ref(),
            scope_roots,
            diagnostics_requested,
            phase_log,
            deadline,
        )?;
        let again = reuse_slots
            && !prepared.outcomes.successful.is_empty()
            && prepared.outcomes.failures.iter().any(capacity_failure)
            && deadline.has_work_budget();
        if !again && retained.is_none() {
            // The common case still collects diagnostics after the other categories.
            return Ok((prepared, None));
        }
        if again {
            pending.retain(|key| {
                prepared
                    .outcomes
                    .failures
                    .iter()
                    .any(|failure| &failure.server_key == key && capacity_failure(failure))
            });
            prepared
                .outcomes
                .failures
                .retain(|failure| !capacity_failure(failure));
        }
        if retained.is_none() {
            let candidates = (!scope_roots.is_empty()).then(|| {
                scoped_coverage_candidates(
                    snapshot,
                    &scope.job,
                    &snapshot.config,
                    Some(deadline.work_at()),
                    include_tests,
                )
            });
            retained = Some((candidates, InspectDiagnosticBatches::default()));
        }
        let (candidates, batches) = retained.as_mut().expect("batch state initialized");
        let not_applicable = if again {
            &[][..]
        } else {
            &applicability.not_applicable
        };
        if let Err(outcome) = batches.collect(
            ctx,
            snapshot,
            &scope.job,
            candidates.as_ref(),
            &prepared.outcomes.failures,
            not_applicable,
            &prepared.outcomes.successful,
            &prepared.gaps,
            deadline.diagnostics_deadline(),
            std::mem::take(&mut prepared.rust_checks),
            !again,
            include_tests,
        ) {
            return Ok((prepared, Some(outcome)));
        }
        if !again {
            let (_, batches) = retained.expect("final batch was collected");
            prepared
                .outcomes
                .successful
                .extend(previous_outcomes.successful);
            prepared
                .outcomes
                .failures
                .extend(previous_outcomes.failures);
            return Ok((prepared, Some(batches.finish(snapshot))));
        }
        // These clients may now be detached by the next admission. Their
        // reports no longer depend on the manager retaining their state.
        for key in &prepared.outcomes.successful {
            protected.remove(key);
        }
        previous_outcomes
            .successful
            .extend(prepared.outcomes.successful);
        previous_outcomes
            .failures
            .extend(prepared.outcomes.failures);
    }
}

pub(super) fn capacity_failure(failure: &ApplicableServerFailure) -> bool {
    matches!(&failure.result, ServerAttemptResult::SpawnFailed { reason, .. }
        if reason.contains("All language-server slots are busy"))
}

pub(super) fn prepare_inspect_lsp_batch(
    ctx: &AppContext,
    applicability: &ApplicableServerSnapshot,
    servers: &[ServerKey],
    capacity: Option<&InspectCapacity<'_>>,
    scope_roots: &[PathBuf],
    diagnostics_requested: bool,
    phase_log: &InspectPhaseLog,
    deadline: InspectRequestDeadline,
) -> Result<PreparedInspectLsp, InspectTerminal> {
    let mut prepared = PreparedInspectLsp::default();
    let startup_started = Instant::now();
    let starts = servers
        .iter()
        .map(|server| {
            (
                server,
                phase_log.start(InspectPhaseEntry::lsp(InspectPhaseId::LspStart, server)),
            )
        })
        .collect::<Vec<_>>();
    let outcomes = start_applicable_servers_concurrently(
        ctx,
        applicability,
        servers,
        deadline.phase_deadline(INSPECT_PHASE_WAIT_CAP),
        capacity,
    );
    if inspect_cancellation_requested() {
        for (_, phase) in starts {
            phase.fail("inspect request cancelled");
        }
        return Err(InspectTerminal::Interrupted(
            "cancelled during language-server startup",
        ));
    }
    for ((server, phase), outcome) in starts.into_iter().zip(outcomes) {
        let deadline_exceeded = outcome.deadline_exceeded.is_some();
        finish_start_phases(vec![(server.clone(), phase)], &outcome);
        prepared.outcomes.successful.extend(outcome.successful);
        if deadline_exceeded && outcome.failures.is_empty() {
            prepared.gaps.push((
                server.clone(),
                InspectProducerWaitGap::StartupTimedOut(startup_started),
            ));
            prepared.outcomes.failures.push(ApplicableServerFailure {
                server_key: server.clone(),
                result: ServerAttemptResult::SpawnFailed {
                    binary: String::new(),
                    reason: startup_timeout_reason(),
                },
            });
        }
        prepared.outcomes.failures.extend(outcome.failures);
    }
    for server in &prepared.outcomes.successful {
        // A warm analyzer may still hold the workspace load from older manifests.
        ctx.lsp_reload_rust_workspace_if_manifests_changed(server, scope_roots);
    }
    if !deadline.has_work_budget() {
        let phase = prepared
            .outcomes
            .successful
            .first()
            .map(|server| InspectPhaseEntry::lsp(InspectPhaseId::LspQuiescence, server));
        return Err(request_deadline_terminal(
            phase.or_else(|| next_phase(applicability)),
            deadline,
        ));
    }
    let quiescence = prepared
        .outcomes
        .successful
        .iter()
        .map(|server| {
            phase_log.start(InspectPhaseEntry::lsp(
                InspectPhaseId::LspQuiescence,
                server,
            ))
        })
        .collect::<Vec<_>>();
    // Rust with automatic checks off needs inspect's own compiler result.
    prepared.rust_checks =
        start_inspect_rust_checks(ctx, &prepared.outcomes.successful, deadline.work_at());
    let wait = if diagnostics_requested {
        wait_for_root_quiescence(
            ctx,
            &prepared.outcomes.successful,
            deadline,
            scope_roots.is_empty(),
        )
    } else {
        Ok((Vec::new(), false, Vec::new()))
    };
    if inspect_cancellation_requested() {
        for phase in quiescence {
            phase.fail("inspect request cancelled");
        }
        return Err(InspectTerminal::Interrupted(
            "cancelled while waiting for language-server quiescence",
        ));
    }
    let (_, blocked, indexing_gaps) = match wait {
        Ok(wait) => wait,
        Err(message) => {
            let failed_phase = phase_log.in_flight_entry();
            for phase in quiescence {
                phase.fail(&message);
            }
            return Err(InspectTerminal::PhaseFailed {
                failed_phase,
                failure_reason: quiescence_failure_reason(&message),
                failure_detail: Some(message),
            });
        }
    };
    if blocked {
        phase_log.note_blocking_wait();
    }
    for (server, phase) in prepared.outcomes.successful.iter().zip(quiescence) {
        if let Some((_, reason)) = indexing_gaps.iter().find(|(key, _)| key == server) {
            phase.fail(reason);
        } else {
            phase.complete();
        }
    }
    prepared.gaps.extend(
        indexing_gaps
            .into_iter()
            .map(|(key, reason)| (key, InspectProducerWaitGap::Quiescence(reason))),
    );
    Ok(prepared)
}

fn startup_timeout_reason() -> String {
    format!(
        "startup wait budget exhausted{}",
        aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", "")
    )
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_lsp_startup_retry() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let inspect = if bare { "inspect" } else { "aft_inspect" };
            assert_eq!(
                super::startup_timeout_reason(),
                format!("startup wait budget exhausted; retry {inspect}"),
                "{catalog}"
            );
        });
    }
}

/// Reserve producers in the plan's order, but overlap their initialize
/// handshakes within the same startup deadline.
///
/// Starting them one after another made the startup budget a sum: on a busy
/// machine a project with a dozen servers spent it on the first few
/// handshakes, and every later server was reported as "startup wait budget
/// exhausted" without ever having been tried. Each start already runs its
/// spawn and `initialize` handshake without the manager lock, so starts of
/// different servers do not wait on each other.
pub(super) fn start_applicable_servers_concurrently(
    ctx: &AppContext,
    applicability: &ApplicableServerSnapshot,
    servers: &[ServerKey],
    startup_deadline: Instant,
    capacity: Option<&InspectCapacity<'_>>,
) -> Vec<ApplicableServerStartOutcomes> {
    let config = ctx.config();
    let manager = ctx.lsp_manager();
    let cancellation = crate::executor::current_job_cancellation();
    let caller = crate::lsp::server_start::current();
    let start = |server: &ServerKey, admitted| {
        let _caller = crate::lsp::server_start::enter(caller.clone());
        let _cancellation = cancellation
            .clone()
            .map(crate::executor::install_job_cancellation);
        let outcome = start_inspect_server_ordered(
            &manager,
            applicability,
            server,
            &config,
            startup_deadline,
            capacity,
            admitted,
        );
        if let Some(token) = &cancellation {
            token.report_progress();
        }
        outcome
    };
    std::thread::scope(|scope| {
        let mut previous: Option<std::sync::mpsc::Receiver<()>> = None;
        let handles = servers
            .iter()
            .map(|server| {
                let (admitted, next) = std::sync::mpsc::channel::<()>();
                let predecessor = previous.replace(next);
                let spawned = std::thread::Builder::new()
                    .name("aft-inspect-lsp-start".into())
                    .spawn_scoped(scope, move || {
                        if let Some(predecessor) = predecessor {
                            // Disconnect also releases the next producer if
                            // this start fails before it reaches admission.
                            let _ = predecessor.recv();
                        }
                        start(server, move || drop(admitted))
                    });
                (server, spawned)
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|(server, spawned)| match spawned {
                Ok(handle) => handle
                    .join()
                    .unwrap_or_else(|_| start_panicked_outcome(server, "server start panicked")),
                Err(error) => start_panicked_outcome(server, &error.to_string()),
            })
            .collect()
    })
}

fn start_panicked_outcome(
    server: &crate::lsp::roots::ServerKey,
    reason: &str,
) -> ApplicableServerStartOutcomes {
    ApplicableServerStartOutcomes {
        failures: vec![ApplicableServerFailure {
            server_key: server.clone(),
            result: crate::lsp::manager::ServerAttemptResult::SpawnFailed {
                binary: String::new(),
                reason: reason.to_string(),
            },
        }],
        ..ApplicableServerStartOutcomes::default()
    }
}
