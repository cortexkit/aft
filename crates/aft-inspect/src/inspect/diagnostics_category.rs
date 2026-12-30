use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aft_base::host_tool_names::{reply_tool_name, ReplyToolNames};

use super::diagnostics_host::DiagnosticsHost;
use super::job::{language_name, InspectSnapshot, JobOutcome, JobScope};
use super::scoped_diagnostics_sweep::{
    producer_key_for_server, producer_keys_for_file, still_checking_reason, sweep_scoped_files,
    sweep_scoped_files_in_pass, ScopedSweep, SCOPED_SWEEP_FILE_CAP,
};
use crate::config::{
    Config, MAX_INSPECT_DIAGNOSTICS_TIMEOUT_MS, MIN_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
};
use crate::lsp::client::RustCheckState;
use crate::lsp::completed_rust_check::SavedCheck;
use crate::lsp::diagnostics::{DiagnosticSeverity, StoredDiagnostic, NO_CURRENT_DIAGNOSTIC_REPORT};
use crate::lsp::manager::{
    language_id_for_extension, ApplicableServerFailure, LspManager, NotApplicableServer,
    ServerAttemptResult,
};
use crate::lsp::registry::{servers_for_file, ServerKind};
use crate::lsp::roots::{ServerKey, XcodeProjectMarkers};
use crate::lsp::tsconfig_membership::{is_ts_js_file, TsconfigMembershipCache};

/// Why diagnostics are unknown while rust-analyzer's `cargo check` (started
/// by an edit's save, or by the server's first analysis) has not finished,
/// or was expected and did not begin in time: the compiler errors it has
/// published describe the files before the edit, or are missing.
#[doc(hidden)]
pub const RUST_CHECK_RUNNING_REASON: &str = "rust-analyzer: cargo check still running; retry";

/// Why a server's Rust diagnostics are not current while its ended check is
/// being certified. Cargo finished; the check's inputs are still being
/// verified against the files the compiler read. Agents see this text, so
/// changing it needs product approval.
#[doc(hidden)]
pub const RUST_CHECK_CERTIFICATION_PENDING_REASON: &str =
    "rust-analyzer: cargo check finished; its inputs are still being verified; retry";

/// Why diagnostics are unknown after inspect's own `cargo check` finished in
/// this request but the follow-up check that the Rust inputs did not change
/// meanwhile ran out of time. The next request reuses the saved result.
fn explicit_check_unverified_reason() -> String {
    let inspect = reply_tool_name("aft_inspect");
    let hint = aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", "");
    format!("cargo check for {inspect} completed, but Rust inputs could not be re-verified before the inspect deadline{hint}")
}

fn explicit_check_running_reason() -> String {
    format!(
        "cargo check running for {}; retry",
        reply_tool_name("aft_inspect")
    )
}

/// Reason for a file whose diagnostics don't yet match its current content.
/// It names a coverage gap and is never used as a checked-clean fallback.
/// Agents see this text, so changing it needs product approval.
#[doc(hidden)]
pub fn current_content_unverified_reason() -> &'static str {
    if !aft_base::tool_gate::reply_tool_available("inspect") {
        return "no diagnostics for the current file content arrived in time";
    }
    // Coverage rows borrow the same reason for many files. Keep one copy per
    // spelling rather than allocating a separate reason string for each row.
    static TEXT: std::sync::LazyLock<[String; 2]> = std::sync::LazyLock::new(|| {
        [ReplyToolNames::Plugin, ReplyToolNames::Bare].map(|names| {
            format!(
                "no diagnostics for the current file content arrived in time; retry {}",
                names.name("aft_inspect")
            )
        })
    });
    &TEXT[usize::from(ReplyToolNames::current() == ReplyToolNames::Bare)]
}

const NO_DIAGNOSTICS_PRODUCER_REASON: &str = "no LSP producer is registered for this file type";
#[doc(hidden)]
pub const UNSUPPORTED_DIAGNOSTICS_REASON_CODE: &str = "language_unsupported";
#[doc(hidden)]
pub const EXCLUDED_BY_TSCONFIG_REASON_CODE: &str = "excluded_by_tsconfig";
#[doc(hidden)]
pub const OUTSIDE_PROJECT_REASON_CODE: &str = "outside_project_folders";
#[doc(hidden)]
pub const OUTSIDE_PROJECT_REASON: &str = "outside this session's project folder";
#[doc(hidden)]
pub const XCODE_PROJECT_ONLY_REASON_CODE: &str = "xcode_project_only";
#[doc(hidden)]
pub const XCODE_PROJECT_ONLY_REASON: &str =
    "they belong to an Xcode project; only Swift packages with a Package.swift are checked";

#[doc(hidden)]
pub enum InspectProducerWaitGap {
    /// The startup wait expired, but the handshake can register the client later.
    StartupTimedOut(Instant),
    /// A started producer was still indexing or checking at the end of the wait.
    Quiescence(String),
}

#[doc(hidden)]
pub fn indexing_wait_reason(elapsed: Duration) -> String {
    let hint = aft_base::host_tool_names::reply_tool_hint(
        "aft_inspect",
        "; retry ",
        " after the server settles",
    );
    format!("still indexing after {:.1}s{hint}", elapsed.as_secs_f64(),)
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_indexing_and_coverage_reasons() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let inspect = if bare { "inspect" } else { "aft_inspect" };
            assert_eq!(
                super::indexing_wait_reason(super::Duration::from_secs(2)),
                format!("still indexing after 2.0s; retry {inspect} after the server settles"),
                "{catalog}"
            );
            assert_eq!(
                super::current_content_unverified_reason(),
                format!(
                    "no diagnostics for the current file content arrived in time; retry {inspect}"
                ),
                "{catalog}"
            );
        });
    }
}

/// The cargo check inspect runs itself for one Rust producer whose automatic
/// checks are off. Its outcome arrives on `outcome`: `Ok` once the result is
/// saved and certified current, or the reason it is unknown together with any
/// compiler rows the check printed, which stay provisional.
#[doc(hidden)]
pub struct InspectRustCheck {
    key: ServerKey,
    outcome: std::sync::mpsc::Receiver<(Result<(), String>, Vec<StoredDiagnostic>)>,
}

/// Start inspect's own cargo check, each on its own thread bounded by
/// `deadline`, for every producer in `producers` that needs one.
///
/// A blocking inspect starts these before it waits for language servers to
/// settle. The analyzer settling cannot certify such a producer, and running
/// the check only after that wait left it a quarter of the request budget;
/// side by side, the check gets the whole wait. The diagnostics phase collects
/// the outcomes with [`run_diagnostics_category`].
#[doc(hidden)]
pub fn start_inspect_rust_checks(
    ctx: &dyn DiagnosticsHost,
    producers: &[ServerKey],
    deadline: Instant,
) -> Vec<InspectRustCheck> {
    let manager = ctx.lsp_manager();
    let worker_policy = manager.lock().rust_worker_policy();
    let work = manager.lock().inspect_rust_check_work(producers);
    work.into_iter()
        .map(|(key, check)| {
            let worker_policy = worker_policy.clone();
            let (sender, outcome) = std::sync::mpsc::sync_channel(1);
            let cancellation = crate::executor::current_job_cancellation();
            let reply_names = ReplyToolNames::current();
            // A thread that cannot start drops the sender, which the
            // diagnostics phase reports as a check that stopped without a result.
            let _ = std::thread::Builder::new()
                .name("aft-inspect-cargo-check".into())
                .spawn(move || {
                    let _names = reply_names.enter();
                    let _cancellation = cancellation.map(crate::executor::install_job_cancellation);
                    let result = match check.try_lock_until(deadline) {
                        None => (Err(explicit_check_running_reason()), Vec::new()),
                        Some(mut check) => {
                            let result = check.run_for_inspect(deadline, || {
                                worker_policy.is_worker()
                                    || crate::executor::current_job_cancellation()
                                        .is_some_and(|token| token.cancel_requested_before_commit())
                            });
                            let reports = if result.is_err() {
                                check.report_rows().cloned().collect()
                            } else {
                                Vec::new()
                            };
                            (result.map(|_| ()), reports)
                        }
                    };
                    let _ = sender.send(result);
                });
            InspectRustCheck { key, outcome }
        })
        .collect()
}

/// Whole-request server budget for blocking inspect. Every phase shares one
/// absolute deadline derived from this value and capped below the interactive
/// client deadline by the inspect command.
#[doc(hidden)]
pub fn inspect_request_timeout(config: &Config) -> Duration {
    Duration::from_millis(config.inspect.diagnostics_timeout_ms.clamp(
        MIN_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
        MAX_INSPECT_DIAGNOSTICS_TIMEOUT_MS,
    ))
}

#[derive(Debug, Clone)]
struct CollectedDiagnostic {
    diagnostic: StoredDiagnostic,
    provisional: bool,
    producer: Option<ServerKey>,
}

/// A scoped file that no producer has authoritatively analyzed. Warm
/// collection cannot prove per-file cleanliness from the global "some server
/// reported" signal, so scoped payloads name these files instead of rendering
/// a confident empty answer.
#[derive(Debug)]
struct ScopedCoverageGap {
    file: PathBuf,
    reason: &'static str,
    cause: CoverageCause,
}

/// Why a scoped file has no authoritative report, attributed to the producer
/// that should have analyzed it. Inspect groups files by this value so one
/// unavailable server over hundreds of files reads as one named cause.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CoverageCause {
    /// Server id (for example `typescript`); `None` when no producer applies.
    producer: Option<String>,
    /// The producer's workspace root; `None` when no root marker was found or
    /// no producer applies.
    root: Option<PathBuf>,
    reason: String,
    reason_code: Option<&'static str>,
}

impl CoverageCause {
    fn unattributed(reason: &str) -> Self {
        Self {
            producer: None,
            root: None,
            reason: reason.to_string(),
            reason_code: None,
        }
    }

    fn for_producer(key: &ServerKey, reason: String) -> Self {
        Self {
            producer: Some(server_id(key)),
            root: Some(key.root.clone()),
            reason,
            reason_code: None,
        }
    }

    fn matches_producer(&self, key: &ServerKey) -> bool {
        self.producer.as_deref() == Some(key.kind.id_str()) && self.root.as_ref() == Some(&key.root)
    }
}

#[derive(Default)]
struct DiagnosticsCollection {
    cargo_disabled_producers: BTreeSet<(String, PathBuf)>,
    // Completed Cargo output can remain useful even when its input fingerprint
    // cannot be certified. Keep these rows separate from stale native publishes.
    uncertified_compiler_reports: Vec<CollectedDiagnostic>,
    diagnostics: Vec<CollectedDiagnostic>,
    producer_reports: Vec<(ServerKey, PathBuf, Vec<CollectedDiagnostic>)>,
    saved_compiler_reports: Vec<(ServerKey, PathBuf, Vec<CollectedDiagnostic>)>,
    server_ran: bool,
    applicability_is_empty: bool,
    /// Unsettled producers, by server id and workspace root, so each gap row
    /// can name the root whose server has not settled.
    servers_pending: BTreeSet<(String, PathBuf)>,
    producer_failures: BTreeMap<String, String>,
    /// `producer_failures` keyed by server instance instead of server id, so a
    /// scoped file can be attributed to the failure of the server for its own
    /// workspace root.
    producer_failures_by_key: HashMap<ServerKey, String>,
    /// Applicable files for unscoped failures, for display only. They do not
    /// change the warm working set's diagnostics authority rules.
    producer_failure_files: HashMap<ServerKey, Vec<PathBuf>>,
    producer_notes: BTreeSet<String>,
    producer_authority: Vec<(String, PathBuf, String)>,
    /// Servers with a root marker but no file to analyze, keyed by server id.
    /// Informational only: an inapplicable server is neither a failure nor a
    /// gap, so it never makes the payload incomplete.
    not_applicable: BTreeMap<String, String>,
    scope_coverage_gaps: Vec<ScopedCoverageGap>,
    scope_walk_truncated: bool,
    /// Whether the producer wait has ended. Settlement alone does not prove
    /// diagnostics authority: a quiescent server may not have reported yet.
    producers_settled: bool,
    /// Empty results certified by a completed Rust check or, for non-Rust
    /// producers, by a successfully initialized client with no analysis pending.
    /// Unscoped inspect does not open files to populate an empty working set.
    authoritative_empty_producers: BTreeSet<String>,
    /// Why each server, by server id and workspace root, had not finished
    /// its initial indexing when the blocking wait ran out. Keyed by root as
    /// well as id so each gap row names the workspace it is about.
    indexing_gaps: BTreeMap<(String, PathBuf), String>,
    /// Server ids and roots of rust-analyzer producers whose `cargo check` had not
    /// finished when the wait ran out. Their published reports lack the
    /// compiler's newest results, so totals cannot be certified.
    checking_producers: BTreeSet<(String, PathBuf)>,
    saved_files: BTreeMap<PathBuf, HashSet<ServerKey>>,
    checking_reasons: BTreeMap<(String, PathBuf), String>,
}

/// Collect diagnostics for the explicit inspect path.
///
/// Both scoped and unscoped requests read the warm working set. A blocking
/// scoped request (`sweep_deadline` set) first asks its started servers to
/// analyze the scoped files (see `scoped_diagnostics_sweep`), because servers
/// publish only for files they were told about; without that step a scoped
/// file nobody had opened stayed unknown even with a working server. The
/// sweep is bounded by a file cap and the deadline, and closes what it
/// opened after the payload is built. Blocking unscoped requests refresh the
/// known working set too; nonblocking requests disclose any unverified files.
///
/// The authority halves differ by design. An unscoped request makes a
/// full-root claim. Rust needs current reports or a completed current compiler
/// check; an idle pre-begin Current state is not check authority. Pyright and
/// basedpyright require an END after publications from an announced/begun run.
/// A short analysis with no run can settle a post-input publication after that
/// publication's two-second grace. Clients that never report progress disclose
/// the separate first_publish_no_analysis_progress rule.
/// Other producers retain the settlement contract: an authoritative report or a
/// non-warming successful client certifies the warm working set, not unopened
/// files. This applies to TypeScript, Biome, oxlint, YAML and bash.
/// A scoped request
/// makes per-file claims: every scoped file must either carry an
/// authoritative producer report or appear as a named gap, because a
/// settled producer cannot prove that a specific file nothing ever analyzed
/// is clean. A collection becomes Fresh after every expected producer has
/// settled (authoritative report or no longer warming) or reached a
/// terminal failure. When the blocking wait reaches its indexing budget,
/// unfinished producers become named gaps and published rows remain explicitly
/// provisional; other categories can still be returned.
#[doc(hidden)]
pub fn run_diagnostics_category(
    ctx: &dyn DiagnosticsHost,
    snapshot: &InspectSnapshot,
    scope: &JobScope,
    scope_was_provided: bool,
    scope_candidates: Option<&ScopedCoverageCandidates>,
    applicability_is_empty: bool,
    producer_failures: &[ApplicableServerFailure],
    not_applicable: &[NotApplicableServer],
    expected_producers: &[ServerKey],
    producer_wait_gaps: &[(ServerKey, InspectProducerWaitGap)],
    sweep_deadline: Option<Instant>,
    rust_checks: Vec<InspectRustCheck>,
    include_tests: bool,
) -> JobOutcome {
    match collect_diagnostics_category(
        ctx,
        snapshot,
        scope,
        scope_was_provided,
        scope_candidates,
        applicability_is_empty,
        producer_failures,
        not_applicable,
        expected_producers,
        producer_wait_gaps,
        sweep_deadline,
        rust_checks,
        include_tests,
        None,
    ) {
        Ok(batch) => batch.into_outcome(snapshot),
        Err(outcome) => outcome,
    }
}

mod batches;
pub use batches::InspectDiagnosticBatches;
use batches::{BatchFilter, CollectedBatch, ScopedBatchCoverage};

#[cfg(all(test, unix))]
mod typescript_refresh_tests;

fn collect_diagnostics_category(
    ctx: &dyn DiagnosticsHost,
    snapshot: &InspectSnapshot,
    scope: &JobScope,
    scope_was_provided: bool,
    scope_candidates: Option<&ScopedCoverageCandidates>,
    applicability_is_empty: bool,
    producer_failures: &[ApplicableServerFailure],
    not_applicable: &[NotApplicableServer],
    expected_producers: &[ServerKey],
    producer_wait_gaps: &[(ServerKey, InspectProducerWaitGap)],
    sweep_deadline: Option<Instant>,
    rust_checks: Vec<InspectRustCheck>,
    include_tests: bool,
    batch: Option<BatchFilter<'_>>,
) -> Result<CollectedBatch, JobOutcome> {
    let manager = ctx.lsp_manager();
    let (keys, include_unmatched, pass_files) = match batch {
        Some(batch) => (
            Some(batch.keys),
            batch.include_unmatched,
            Some(batch.pass_files),
        ),
        None => (None, true, None),
    };
    let accepts = |key: &ServerKey| keys.is_none_or(|keys| keys.contains(key));
    // Without the right to a server's start, the caller only reads what is
    // stored: no file is opened in a server and no compiler lookup runs.
    let stored_only = crate::lsp::server_start::refused();
    // A scoped request reports on the servers of its own files only, so a
    // server started earlier for another part of the project cannot add its
    // notes or failures to this answer.
    let scoped = scope_was_provided.then(|| {
        let mut membership = TsconfigMembershipCache::new();
        let mut applicable_keys = |file: &Path| {
            let mut keys = inspect_producer_keys_for_file(snapshot, file);
            keys.retain(|key| !membership.excludes_producer(file, key));
            keys
        };
        let mut candidates = scope_candidates.map_or_else(
            || {
                scoped_coverage_candidates(
                    snapshot,
                    scope,
                    &snapshot.config,
                    sweep_deadline,
                    include_tests,
                )
            },
            Clone::clone,
        );
        let scope_files = candidates.files.len();
        if let Some(batch_keys) = keys {
            candidates.files.retain(|file| {
                let keys = applicable_keys(file);
                keys.iter().any(|key| batch_keys.contains(key))
                    || (include_unmatched && keys.is_empty())
            });
        }
        let producer_keys = candidates
            .files
            .iter()
            .flat_map(|file| applicable_keys(file))
            .filter(accepts)
            .collect::<HashSet<_>>();
        (candidates, producer_keys, scope_files)
    });
    let mut explicit_check_reasons = HashMap::new();
    let mut explicit_checks_completed = HashSet::new();
    let mut explicit_reports = Vec::new();
    for check in rust_checks {
        let outcome = loop {
            if crate::executor::current_job_cancelled() {
                return Err(JobOutcome::Failed {
                    message: "inspect request cancelled".into(),
                });
            }
            let wait = sweep_deadline.map_or(Duration::ZERO, |deadline| {
                deadline.saturating_duration_since(Instant::now())
            });
            match check
                .outcome
                .recv_timeout(wait.min(Duration::from_millis(50)))
            {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    if sweep_deadline.is_some_and(|deadline| Instant::now() < deadline) =>
                {
                    continue
                }
                outcome => break outcome,
            }
        };
        match outcome {
            Ok((Ok(()), _)) => {
                explicit_checks_completed.insert(check.key);
            }
            Ok((Err(reason), reports)) => {
                explicit_reports.extend(reports);
                explicit_check_reasons.insert(check.key, reason);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                explicit_check_reasons.insert(check.key, explicit_check_running_reason());
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                explicit_check_reasons.insert(
                    check.key,
                    format!(
                        "{inspect}: cargo check stopped without a result{hint}",
                        inspect = reply_tool_name("aft_inspect"),
                        hint = aft_base::host_tool_names::reply_tool_hint(
                            "aft_inspect",
                            "; retry ",
                            ""
                        ),
                    ),
                );
            }
        }
    }
    let validate_saved = || {
        let deadline = sweep_deadline
            .unwrap_or_else(|| Instant::now() + crate::lsp::completed_rust_check::BUDGET)
            .min(Instant::now() + crate::lsp::completed_rust_check::BUDGET);
        let mut saved =
            crate::lsp::manager::LspManager::saved_rust_checks_unlocked(&manager, deadline);
        // An external check must not mark a producer as ready for an unscoped
        // inspect, even when the session still has approval for the folder.
        saved.retain(|key, _| {
            accepts(key) && (scoped.is_some() || key.root.starts_with(&snapshot.project_root))
        });
        saved
    };
    let collect = |sweep: Option<&ScopedSweep>| {
        if applicability_is_empty {
            // With no applicable producer, there is no diagnostic artifact to wait for.
            DiagnosticsCollection {
                applicability_is_empty: true,
                ..DiagnosticsCollection::default()
            }
        } else {
            collect_warm_batch(
                ctx,
                snapshot,
                expected_producers,
                scoped.as_ref().map(|(_, producer_keys, _)| producer_keys),
                scoped
                    .as_ref()
                    .map(|(candidates, _, _)| candidates.files.as_slice()),
                sweep,
                producer_wait_gaps,
                keys,
            )
        }
    };
    let warming_inputs = if scoped.is_some()
        && sweep_deadline.is_some()
        && !applicability_is_empty
        && !expected_producers.is_empty()
    {
        let lsp = manager.lock();
        expected_producers
            .iter()
            .map(|key| Some((key, lsp.warming_rust_check_input_stamp(key)?)))
            .collect::<Option<HashMap<_, _>>>()
    } else {
        None
    };
    // Read the warm store before validating a cold Rust record. If it avoids
    // all per-file work, the validation already follows the last read and does
    // not need a second, potentially slow, fingerprint.
    let early_collection = warming_inputs.as_ref().map(|_| collect(None));
    let saved = validate_saved();
    let warm_files = if scoped.is_none() {
        let files = manager.lock().diagnostic_working_files();
        files
            .into_iter()
            .filter(|file| file.starts_with(&snapshot.project_root))
            .filter(|file| {
                keys.is_none()
                    || inspect_producer_keys_for_file(snapshot, file)
                        .iter()
                        .any(accepts)
            })
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut sweep = match (&scoped, sweep_deadline.filter(|_| !stored_only)) {
        (Some((candidates, _, _)), Some(deadline)) if !applicability_is_empty => {
            Some(sweep_scoped_files_in_pass(
                ctx,
                &snapshot.config,
                &snapshot.project_root,
                &snapshot.approved_project_folders,
                &candidates.files,
                expected_producers,
                |key, file| saved.get(key).is_some_and(|check| check.covers(file)),
                deadline,
                pass_files,
                true,
            ))
        }
        (None, Some(deadline)) if !applicability_is_empty && !warm_files.is_empty() => {
            let refresh = warm_diagnostics_refresh_files(&manager.lock(), &warm_files, &saved);
            Some(sweep_scoped_files(
                ctx,
                &snapshot.config,
                &snapshot.project_root,
                &refresh,
                expected_producers,
                |_, _| false,
                deadline,
            ))
        }
        _ => None,
    };
    if let Some(sweep) = &mut sweep {
        sweep.revalidate_requested_reports();
    }
    let inputs_unchanged = || {
        warming_inputs.as_ref().is_some_and(|inputs| {
            let lsp = manager.lock();
            inputs
                .iter()
                .all(|(key, stamp)| lsp.warming_rust_check_input_stamp(key) == Some(*stamp))
        })
    };
    let reuse_saved = warming_inputs.as_ref().is_some_and(|inputs| {
        !saved.is_empty()
            && saved.keys().all(|key| inputs.contains_key(key))
            && sweep
                .as_ref()
                .is_some_and(|sweep| sweep.eligible_files.is_empty())
    });
    let early_collection = if reuse_saved {
        // A watcher edit can arrive after the fingerprint. Deliver queued events
        // before checking the input stamps, even though no files were opened.
        ctx.forward_queued_watcher_changes();
        early_collection.filter(|_| inputs_unchanged())
    } else {
        None
    };
    let reuse_saved = early_collection.is_some();
    let mut collection = early_collection.unwrap_or_else(|| collect(sweep.as_ref()));
    // Collection may have replaced a startup timeout with a live indexing
    // gap. Record only the failures it didn't replace before adding gaps
    // from the earlier quiescence wait.
    collection.record_producer_failures(producer_failures, &snapshot.project_root);
    collection
        .indexing_gaps
        .extend(
            producer_wait_gaps
                .iter()
                .filter_map(|(server, gap)| match gap {
                    InspectProducerWaitGap::Quiescence(reason) => {
                        Some(((server_id(server), server.root.clone()), reason.clone()))
                    }
                    InspectProducerWaitGap::StartupTimedOut(_) => None,
                }),
        );
    for key in expected_producers {
        if let Some(authority) = manager.lock().analysis_progress_authority(key) {
            collection.producer_authority.push((
                server_id(key),
                key.root.clone(),
                authority.to_string(),
            ));
            let explanation = if authority == "document_pull" {
                "file authority comes from its document diagnostic response; no timing grace"
            } else {
                "post-input publications can settle after a 2s no-run grace; announced or begun runs require END after publication"
            };
            collection.producer_notes.insert(format!(
                "{} @ {}: diagnostics authority={authority} ({explanation})",
                server_id(key),
                display_root(snapshot, &key.root)
            ));
        }
    }
    // A producer whose `cargo check` was still running is not indexing. Its
    // gap moves from `indexing_gaps` to `checking_producers`, so it is not
    // treated as a warming server, whose provisional rows would be shown.
    collection.indexing_gaps.retain(|producer, reason| {
        let checking = reason.starts_with("rust-analyzer: cargo check");
        if checking {
            collection.checking_producers.insert(producer.clone());
            collection
                .checking_reasons
                .insert(producer.clone(), reason.clone());
        }
        !checking
    });
    if let Some(sweep) = &sweep {
        collection.checking_producers.extend(
            sweep
                .still_checking
                .iter()
                .map(|key| (server_id(key), key.root.clone())),
        );
    }
    if scoped.is_none() && !collection.producer_failures_by_key.is_empty() {
        collection.record_unscoped_failure_files(snapshot, scope, sweep_deadline, include_tests);
    }
    collection.not_applicable = not_applicable
        .iter()
        .map(|server| (server.server_id.clone(), server.reason()))
        .collect();
    if scoped.is_none() {
        let lsp = manager.lock();
        collection.record_unscoped_unverified_files(
            &snapshot.project_root,
            lsp.unverified_diagnostic_files(),
            sweep.as_ref(),
            accepts,
        );
        // An opened document with no publication is unknown too. A report with
        // no document version must never turn that absence into checked-clean.
        for file in &warm_files {
            if !lsp.has_diagnostic_report_for_file(file)
                && !collection
                    .scope_coverage_gaps
                    .iter()
                    .any(|gap| gap.file == *file)
                && !sweep.as_ref().is_some_and(|sweep| {
                    sweep
                        .requested_reports
                        .iter()
                        .any(|((path, _), result)| path == file && result.is_ok())
                })
            {
                let mut keys = inspect_producer_keys_for_file(snapshot, file);
                keys.retain(accepts);
                if keys.is_empty() && !include_unmatched {
                    continue;
                }
                let causes = if keys.is_empty() {
                    vec![CoverageCause::unattributed(
                        current_content_unverified_reason(),
                    )]
                } else {
                    keys.iter()
                        .map(|key| {
                            CoverageCause::for_producer(
                                key,
                                current_content_unverified_reason().into(),
                            )
                        })
                        .collect()
                };
                collection
                    .scope_coverage_gaps
                    .extend(causes.into_iter().map(|cause| ScopedCoverageGap {
                        file: file.clone(),
                        reason: current_content_unverified_reason(),
                        cause,
                    }));
            }
        }
    }
    for (id, root) in &collection.checking_producers {
        let key = ServerKey {
            kind: ServerKind::Rust,
            root: root.clone(),
        };
        collection.checking_reasons.insert(
            (id.clone(), root.clone()),
            manager.lock().rust_check_running_reason(&key),
        );
    }

    // Revalidate after per-file work. A successful early validation only skips
    // the cold wait; it cannot certify inputs which changed during that wait.
    let saved = if reuse_saved && inputs_unchanged() {
        saved
    } else {
        validate_saved()
    };
    // A cargo check that completed during this request still needs this
    // re-verification, which is bounded by the same phase deadline the check
    // used. When it runs out of time the producer stays unknown, but its reason
    // must say the check finished rather than that one is still required.
    for key in explicit_checks_completed {
        if !saved.contains_key(&key) && !explicit_check_reasons.contains_key(&key) {
            explicit_check_reasons.insert(key, explicit_check_unverified_reason());
        }
    }
    for (key, check) in saved {
        if scoped
            .as_ref()
            .is_some_and(|(_, producers, _)| !producers.contains(&key))
        {
            continue;
        }
        let lsp = manager.lock();
        if scoped.is_none() && (!lsp.has_client(&key) || lsp.server_is_warming(&key)) {
            collection
                .servers_pending
                .insert((server_id(&key), key.root.clone()));
        }
        collection.apply_saved_check(
            snapshot,
            &key,
            check,
            scoped.as_ref().map(|(files, _, _)| &*files.files),
            |row| lsp.is_compiler_only_merge_input(&key, row),
        );
    }

    for (key, reason) in explicit_check_reasons {
        let producer = (server_id(&key), key.root.clone());
        collection.servers_pending.remove(&producer);
        collection.indexing_gaps.remove(&producer);
        collection.checking_producers.insert(producer.clone());
        collection.checking_reasons.insert(producer, reason);
    }
    if manager.lock().rust_cargo_disabled_for_worker() {
        let scope_producers = scoped
            .as_ref()
            .map(|(_, keys, _)| keys.clone())
            .unwrap_or_else(|| scope_producer_keys(snapshot, scope, include_tests));
        for key in expected_producers
            .iter()
            .chain(producer_failures.iter().map(|failure| &failure.server_key))
            .chain(scope_producers.iter())
            .filter(|key| key.kind == ServerKind::Rust)
        {
            collection
                .cargo_disabled_producers
                .insert((server_id(key), key.root.clone()));
        }
    }
    collection
        .uncertified_compiler_reports
        .extend(
            explicit_reports
                .into_iter()
                .map(|diagnostic| CollectedDiagnostic {
                    diagnostic,
                    provisional: true,
                    producer: None,
                }),
        );

    if let Some((candidates, _, scope_files)) = &scoped {
        // A registered document pull certifies only its own scoped file. Other
        // open files may still have workspace progress; that cannot downgrade
        // successful file pulls or certify any unrequested file.
        {
            let lsp = manager.lock();
            for key in expected_producers {
                if lsp.analysis_progress_authority(key) != Some("document_pull") {
                    continue;
                }
                let files = candidates
                    .files
                    .iter()
                    .filter(|file| inspect_producer_keys_for_file(snapshot, file).contains(key))
                    .collect::<Vec<_>>();
                if !files.is_empty()
                    && files
                        .iter()
                        .all(|file| lsp.analysis_progress_certifies_file(key, file))
                {
                    let producer = (server_id(key), key.root.clone());
                    collection.indexing_gaps.remove(&producer);
                    collection.servers_pending.remove(&producer);
                }
            }
            collection.producers_settled = collection.servers_pending.is_empty();
        }
        collection.apply_scope(scope);
        collection.scope_walk_truncated = !candidates.walk_complete;
        collection.record_scope_coverage_gaps(
            ctx,
            snapshot,
            &candidates.files,
            sweep.as_ref(),
            keys,
        );
        // Per-file gaps account for enumerated files; a truncated walk adds a
        // separate gap for files we could not inventory. Neither needs global
        // quiescence signals that may describe files outside the scope.
        let uncovered = collection
            .scope_coverage_gaps
            .iter()
            .map(|gap| gap.file.clone())
            .collect::<HashSet<_>>();
        let mut causes_by_file: HashMap<_, Vec<_>> = HashMap::new();
        for gap in &collection.scope_coverage_gaps {
            causes_by_file
                .entry(&gap.file)
                .or_default()
                .push(&gap.cause);
        }
        // Warm storage can retain a prior certificate for feedback, but a fresh
        // scoped reply must not label a cached, unanswered file as complete.
        let row_is_uncovered = |row: &CollectedDiagnostic| {
            let file = &row.diagnostic.file;
            if let Some(key) = row.producer.as_ref() {
                causes_by_file.get(file).is_some_and(|causes| {
                    causes
                        .iter()
                        .any(|cause| cause.producer.is_none() || cause.matches_producer(key))
                })
            } else {
                uncovered.contains(file)
            }
        };
        for row in &mut collection.diagnostics {
            row.provisional |= row_is_uncovered(row);
        }
        for (_, _, rows) in &mut collection.producer_reports {
            for row in rows {
                row.provisional |= row_is_uncovered(row);
            }
        }
        let coverage = sweep.as_mut().map(|sweep| {
            let coverage = ScopedBatchCoverage {
                eligible: sweep
                    .eligible_files
                    .iter()
                    .chain(collection.saved_files.keys())
                    .cloned()
                    .collect(),
                not_examined: sweep.not_examined.keys().cloned().collect(),
            };
            sweep.close_opened(ctx);
            coverage
        });
        return Ok(CollectedBatch {
            collection,
            scope_files: Some(*scope_files),
            coverage,
        });
    }

    if keys.is_some()
        || collection.is_reportable()
        || !collection.indexing_gaps.is_empty()
        || !collection.checking_producers.is_empty()
        || !collection.cargo_disabled_producers.is_empty()
    {
        Ok(CollectedBatch {
            collection,
            scope_files: None,
            coverage: None,
        })
    } else {
        Err(JobOutcome::pending(true))
    }
}

#[cfg(test)]
fn collect_warm_working_set(
    ctx: &dyn DiagnosticsHost,
    snapshot: &InspectSnapshot,
    expected_producers: &[ServerKey],
    scope_producers: Option<&HashSet<ServerKey>>,
    scoped_files: Option<&[PathBuf]>,
    sweep: Option<&ScopedSweep>,
    producer_wait_gaps: &[(ServerKey, InspectProducerWaitGap)],
) -> DiagnosticsCollection {
    collect_warm_batch(
        ctx,
        snapshot,
        expected_producers,
        scope_producers,
        scoped_files,
        sweep,
        producer_wait_gaps,
        None,
    )
}

fn collect_warm_batch(
    ctx: &dyn DiagnosticsHost,
    snapshot: &InspectSnapshot,
    expected_producers: &[ServerKey],
    scope_producers: Option<&HashSet<ServerKey>>,
    scoped_files: Option<&[PathBuf]>,
    sweep: Option<&ScopedSweep>,
    producer_wait_gaps: &[(ServerKey, InspectProducerWaitGap)],
    batch_keys: Option<&HashSet<ServerKey>>,
) -> DiagnosticsCollection {
    let manager = ctx.lsp_manager();
    let mut collection = DiagnosticsCollection::default();
    let mut tsconfig_membership = TsconfigMembershipCache::new();
    let accepts_producer = |key: &ServerKey| batch_keys.is_none_or(|keys| keys.contains(key));
    // External workspace servers can publish unrelated files too. Retain only
    // the requested files outside the project; unscoped collection stays local.
    let scoped_files = scoped_files.map(|files| {
        files
            .iter()
            .map(|file| crate::path_identity::canonicalize_normalized(file))
            .collect::<HashSet<_>>()
    });
    let project_root = crate::path_identity::canonicalize_normalized(&snapshot.project_root);
    let accepts_file = |file: &Path| {
        let file = crate::path_identity::canonicalize_normalized(file);
        file.starts_with(&project_root)
            || scoped_files
                .as_ref()
                .is_some_and(|files| files.contains(&file))
    };
    let replaced_by_scoped_request = |server: &ServerKey, file: &Path| {
        sweep.is_some_and(|sweep| {
            sweep
                .requested_reports
                .contains_key(&(file.to_path_buf(), server.clone()))
        })
    };
    // Watcher changes still queued for the manager lock have not reached the
    // servers; deliver them first so the state read below accounts for them.
    ctx.forward_queued_watcher_changes();
    {
        let mut lsp = manager.lock();
        // Live language-server diagnostics come from queued events and the
        // warm store. Completed compiler-check snapshots are applied separately
        // below; this read does not open files or spawn servers.
        lsp.drain_events();
        collection.server_ran = lsp.has_any_diagnostic_reports();
        collection.producer_reports = lsp
            .authoritative_diagnostic_reports()
            .filter(|(server, file, _)| {
                accepts_producer(server)
                    && !replaced_by_scoped_request(server, file)
                    && accepts_file(file)
                    && accepts_diagnostics_boundary(snapshot, server, file)
                    && !tsconfig_membership.excludes_producer(file, server)
            })
            .map(|(server, file, diagnostics)| {
                (
                    server.clone(),
                    file.to_path_buf(),
                    diagnostics
                        .iter()
                        .map(|diagnostic| CollectedDiagnostic {
                            diagnostic: diagnostic.clone(),
                            provisional: false,
                            producer: Some(server.clone()),
                        })
                        .collect(),
                )
            })
            .collect();
        // Every producer inspect started remains an obligation even if its
        // client exits. Rust finishing its startup analysis does not mean the
        // compiler check has finished. A completed current check certifies zero
        // without reports. Recheck after draining events:
        // progress can arrive after the earlier quiescence wait returned.
        let mut producers = if expected_producers.is_empty() {
            lsp.active_server_keys()
        } else {
            expected_producers.to_vec()
        };
        producers.retain(accepts_producer);
        if let Some(scope_producers) = scope_producers {
            producers.retain(|server| scope_producers.contains(server));
        } else if producer_wait_gaps
            .iter()
            .any(|(_, gap)| matches!(gap, InspectProducerWaitGap::StartupTimedOut(_)))
        {
            // A detached handshake may register after the startup wait gave
            // up. Observe it under the same lock as the settlement check so
            // its live warming state and its gap agree.
            let active = lsp.active_server_keys();
            for (key, gap) in producer_wait_gaps {
                let InspectProducerWaitGap::StartupTimedOut(started) = gap else {
                    continue;
                };
                if active.contains(key)
                    && lsp.server_is_warming(key)
                    && !lsp.producer_has_settled(key)
                {
                    if !producers.contains(key) {
                        producers.push(key.clone());
                    }
                    collection.indexing_gaps.insert(
                        (server_id(key), key.root.clone()),
                        indexing_wait_reason(started.elapsed()),
                    );
                }
            }
        }
        for server in &producers {
            if let Some(note) = lsp.producer_warning(server) {
                collection.producer_notes.insert(note.to_string());
            }
            if let Some(reason) = lsp.producer_failure(server) {
                collection
                    .producer_failures
                    .insert(server_id(server), reason.to_string());
                collection
                    .producer_failures_by_key
                    .insert(server.clone(), reason.to_string());
            }
            let key = (server_id(server), server.root.clone());
            if scope_producers.is_some()
                && server.kind == ServerKind::Rust
                && lsp.rust_automatic_checks_disabled(server)
                && lsp.producer_failure(server).is_none()
            {
                // Native per-file reports cannot certify a compiler check.
                // A validated completed-check snapshot settles this gap below.
                collection.checking_producers.insert(key.clone());
                collection
                    .checking_reasons
                    .insert(key.clone(), lsp.rust_check_running_reason(server));
            }
            if scope_producers.is_none()
                && lsp.producer_failure(server).is_none()
                && !lsp.server_is_warming(server)
            {
                let reported = lsp.has_authoritative_report_for_server(server);
                if server.kind == ServerKind::Rust {
                    if lsp.rust_automatic_checks_disabled(server)
                        || lsp.rust_check_state(server) != RustCheckState::Current
                        || (!reported && !lsp.rust_check_completed_current(server))
                    {
                        collection.checking_producers.insert(key.clone());
                        collection
                            .checking_reasons
                            .insert(key.clone(), lsp.rust_check_running_reason(server));
                    } else if !reported {
                        collection
                            .authoritative_empty_producers
                            .insert(server_id(server));
                    }
                } else if !reported && lsp.has_client(server) {
                    collection
                        .authoritative_empty_producers
                        .insert(server_id(server));
                } else if !reported {
                    let reason = format!(
                        "producer exited without an authoritative diagnostic result{}",
                        aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", "")
                    );
                    collection
                        .producer_failures
                        .insert(server_id(server), reason.clone());
                    // Keyed by server as well, so the gap row names the
                    // workspace root like every other failed-producer row.
                    collection
                        .producer_failures_by_key
                        .insert(server.clone(), reason);
                }
            }
            // Pyright's in-process refresh can still be reporting workspace
            // progress after all requested document pulls have already answered.
            let scoped_pyright_answered = scope_producers.is_some()
                && sweep.is_some_and(|sweep| sweep.pyright_pull_covers_scope(server));
            if !scoped_pyright_answered
                && !lsp.producer_has_settled(server)
                && !collection.checking_producers.contains(&key)
            {
                collection.servers_pending.insert(key);
            }
        }
        collection.producers_settled =
            !producers.is_empty() && collection.servers_pending.is_empty();
        collection.diagnostics = lsp
            .current_diagnostic_reports()
            .filter(|(server, file, _)| {
                accepts_producer(server) && !replaced_by_scoped_request(server, file)
            })
            .flat_map(|(server, _, entry)| {
                entry
                    .diagnostics
                    .iter()
                    .map(|diagnostic| CollectedDiagnostic {
                        diagnostic: diagnostic.clone(),
                        provisional: entry.provisional,
                        producer: Some(server.clone()),
                    })
            })
            .collect();
    }

    if let Some(sweep) = sweep {
        for ((file, server), result) in &sweep.requested_reports {
            if !accepts_file(file) || tsconfig_membership.excludes_producer(file, server) {
                continue;
            }
            if let Ok(diagnostics) = result {
                let rows = diagnostics
                    .iter()
                    .map(|diagnostic| CollectedDiagnostic {
                        diagnostic: diagnostic.clone(),
                        provisional: false,
                        producer: Some(server.clone()),
                    })
                    .collect::<Vec<_>>();
                collection.server_ran = true;
                collection.diagnostics.extend(rows.clone());
                collection
                    .producer_reports
                    .push((server.clone(), file.clone(), rows));
            }
        }
    }

    collection.diagnostics.retain(|diagnostic| {
        accepts_file(&diagnostic.diagnostic.file)
            && diagnostic.producer.as_ref().is_none_or(|key| {
                accepts_diagnostics_boundary(snapshot, key, &diagnostic.diagnostic.file)
                    && !tsconfig_membership.excludes_producer(&diagnostic.diagnostic.file, key)
            })
    });
    collection
}

/// Per-file diagnostic coverage verdict for scoped requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopedFileCoverage {
    /// A registered producer holds an authoritative (neither stale nor
    /// warming) report for the file, including an empty checked-clean report.
    Covered,
    /// No LSP producer is registered for this file type.
    NoProducer,
    /// Producers are registered but none has a current report for the file.
    NoReport,
    /// Only warming (provisional) reports exist: the reporting server has not
    /// reached quiescence yet.
    Warming,
}

/// Test hook: force every scoped file to read as authoritatively covered.
/// Mutation control for the per-file authority check — with this forced, a
/// scoped request for a file nothing ever analyzed returns a confident empty
/// payload instead of a named gap, exactly the regression the coverage gap
/// exists to prevent.
///
/// The flag is per thread: the nonblocking inspect path computes coverage on
/// the calling thread, and a process-wide flag leaked into scoped inspects
/// that other tests ran at the same time, removing their expected gaps.
pub fn force_scoped_diagnostic_coverage_for_test(forced: bool) {
    FORCE_SCOPED_DIAGNOSTIC_COVERAGE.with(|flag| flag.set(forced));
}

thread_local! {
    static FORCE_SCOPED_DIAGNOSTIC_COVERAGE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

// A server can outlive a folder's approval, but its reports cannot certify
// files for a request that no longer has that workspace boundary.
fn accepts_diagnostics_boundary(snapshot: &InspectSnapshot, key: &ServerKey, file: &Path) -> bool {
    !key.kind.is_project_bounded()
        || file.starts_with(&snapshot.project_root)
        || snapshot
            .diagnostics_project_folder(file)
            .is_some_and(|folder| key.root.starts_with(folder))
}

fn scoped_file_coverage(
    ctx: &dyn DiagnosticsHost,
    snapshot: &InspectSnapshot,
    file: &Path,
    batch_keys: Option<&HashSet<ServerKey>>,
    excluded_typescript: bool,
) -> ScopedFileCoverage {
    if FORCE_SCOPED_DIAGNOSTIC_COVERAGE.with(std::cell::Cell::get) {
        return ScopedFileCoverage::Covered;
    }
    if servers_for_file(file, &snapshot.config).is_empty() {
        return ScopedFileCoverage::NoProducer;
    }
    let file = crate::path_identity::normalize_path(file);
    let manager = ctx.lsp_manager();
    let lsp = manager.lock();
    let accepts = |key: &ServerKey| {
        batch_keys.is_none_or(|keys| keys.contains(key))
            && accepts_diagnostics_boundary(snapshot, key, &file)
            && !(excluded_typescript && key.kind.is_typescript())
    };
    if lsp.has_authoritative_report_for_file_matching(&file, accepts) {
        return ScopedFileCoverage::Covered;
    }
    if batch_keys.map_or_else(
        || !excluded_typescript && lsp.has_diagnostic_report_for_file(&file),
        |keys| {
            keys.iter()
                .any(|key| accepts(key) && lsp.has_diagnostic_report_for_server_file(key, &file))
        },
    ) {
        // Reports exist but every one is warming (provisional): the server
        // published before reaching quiescence, so its view is not
        // authoritative yet.
        return ScopedFileCoverage::Warming;
    }
    ScopedFileCoverage::NoReport
}

#[derive(Clone)]
#[doc(hidden)]
pub struct ScopedCoverageCandidates {
    pub files: Vec<PathBuf>,
    pub walk_complete: bool,
}

/// Track budget rejection separately from iterator exhaustion: both end a walk,
/// but only exhaustion proves the inventory is complete.
#[derive(Clone)]
#[doc(hidden)]
pub struct ScopeWalkBudget {
    deadline: Instant,
    entry_limit: usize,
    visited: Arc<AtomicUsize>,
    truncated: Arc<AtomicBool>,
}

impl ScopeWalkBudget {
    #[doc(hidden)]
    pub fn new(deadline: Option<Instant>) -> Self {
        Self::with_entry_limit(deadline, 200_000)
    }

    fn with_entry_limit(deadline: Option<Instant>, entry_limit: usize) -> Self {
        Self {
            deadline: deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(10)),
            entry_limit,
            visited: Arc::new(AtomicUsize::new(0)),
            truncated: Arc::new(AtomicBool::new(false)),
        }
    }

    #[doc(hidden)]
    pub fn keep_walking(&self) -> bool {
        let allowed = Instant::now() < self.deadline
            && self.visited.fetch_add(1, Ordering::Relaxed) < self.entry_limit;
        if !allowed {
            self.truncated.store(true, Ordering::Relaxed);
        }
        allowed
    }

    #[doc(hidden)]
    pub fn complete(&self) -> bool {
        !self.truncated.load(Ordering::Relaxed)
    }
}

#[doc(hidden)]
pub fn scope_walk_gap() -> Value {
    serde_json::json!({
        "kind": "analysis_incomplete",
        "producer": "scoped file walk",
        "reason": format!("scope_walk_truncated: the scoped file walk reached its entry limit or deadline; file counts are lower bounds and unvisited files remain unchecked; narrow scope{}", aft_base::host_tool_names::reply_tool_hint("aft_inspect", " or retry ", "")),
    })
}

/// Enumerate the files a scoped diagnostics verdict must cover.
///
/// Explicit file roots are always candidates: naming a file is a direct claim
/// on its diagnostics, including the "no producer applies" case. Directory
/// roots use the bounded project-file walker and the same ignore rules as the
/// project census and the language-server discovery exclusions;
/// only files with a registered producer are candidates there, because
/// directories inevitably contain non-code files nobody expects diagnostics
/// for. Files excluded by TypeScript's config remain candidates if another
/// producer applies. Explicit file roots stay candidates even when excluded.
#[doc(hidden)]
pub fn scoped_coverage_candidates(
    snapshot: &InspectSnapshot,
    scope: &JobScope,
    config: &Config,
    deadline: Option<Instant>,
    include_tests: bool,
) -> ScopedCoverageCandidates {
    scoped_coverage_candidates_with_budget(
        snapshot,
        scope,
        config,
        ScopeWalkBudget::new(deadline),
        include_tests,
        false,
    )
}

/// Include documents and data files after the normal scope census is empty.
#[doc(hidden)]
pub fn scoped_coverage_all_files(
    snapshot: &InspectSnapshot,
    scope: &JobScope,
    config: &Config,
    deadline: Option<Instant>,
    include_tests: bool,
) -> ScopedCoverageCandidates {
    scoped_coverage_candidates_with_budget(
        snapshot,
        scope,
        config,
        ScopeWalkBudget::new(deadline),
        include_tests,
        true,
    )
}

fn scoped_coverage_candidates_with_budget(
    snapshot: &InspectSnapshot,
    scope: &JobScope,
    config: &Config,
    budget: ScopeWalkBudget,
    include_tests: bool,
    include_unsupported: bool,
) -> ScopedCoverageCandidates {
    let roots = if scope.roots().is_empty() {
        vec![snapshot.project_root.clone()]
    } else {
        scope.roots().to_vec()
    }
    .into_iter()
    .map(|root| crate::path_identity::canonicalize_normalized(&root))
    .collect::<Vec<_>>();

    let mut candidates = BTreeSet::new();
    // A directory's raw entries, not just its recognized source files, must
    // consume the budget so an ignored or unsupported tree cannot stall inspect.
    let mut tsconfig_membership = TsconfigMembershipCache::new();
    for root in roots {
        if root.is_file() {
            candidates.insert(root);
            continue;
        }
        let walk_budget = budget.clone();
        let walk_root = root.clone();
        let walker = crate::callgraph::walk_project_paths_while(
            &root,
            if crate::data_layer::read_fence::active() {
                crate::project_walk::IgnoreFileAccess::Fenced
            } else {
                crate::project_walk::IgnoreFileAccess::Allowed
            },
            move |path| {
                let depth = path
                    .strip_prefix(&walk_root)
                    .map_or(0, |path| path.components().count());
                !crate::lsp::roots::skip_in_server_walk_with_tests(
                    &path.file_name().unwrap_or_default().to_string_lossy(),
                    depth,
                    include_tests,
                )
            },
            move || walk_budget.keep_walking(),
        );
        for path in walker {
            let servers = servers_for_file(&path, config);
            if (servers.is_empty() && !include_unsupported) || scope.denies(&path) {
                continue;
            }
            if !include_unsupported && servers.iter().any(|server| server.kind.is_typescript()) {
                let mut keys = servers
                    .into_iter()
                    .filter_map(|def| {
                        producer_key_for_server(
                            &path,
                            config,
                            &snapshot.project_root,
                            &snapshot.approved_project_folders,
                            def,
                        )
                    })
                    .peekable();
                if keys.peek().is_some()
                    && keys.all(|key| tsconfig_membership.excludes_producer(&path, &key))
                {
                    continue;
                }
            }
            candidates.insert(path);
        }
    }

    ScopedCoverageCandidates {
        files: candidates.into_iter().collect(),
        walk_complete: budget.complete(),
    }
}

/// The language servers that would analyze the files of a request scope.
#[doc(hidden)]
pub fn scope_producer_keys(
    snapshot: &InspectSnapshot,
    scope: &JobScope,
    include_tests: bool,
) -> HashSet<ServerKey> {
    let mut membership = TsconfigMembershipCache::new();
    scoped_coverage_candidates(snapshot, scope, &snapshot.config, None, include_tests)
        .files
        .iter()
        .flat_map(|file| {
            let mut keys = inspect_producer_keys_for_file(snapshot, file);
            keys.retain(|key| !membership.excludes_producer(file, key));
            keys
        })
        .collect()
}

fn inspect_producer_keys_for_file(snapshot: &InspectSnapshot, file: &Path) -> Vec<ServerKey> {
    producer_keys_for_file(
        file,
        &snapshot.config,
        &snapshot.project_root,
        &snapshot.approved_project_folders,
    )
}

impl DiagnosticsCollection {
    fn apply_saved_check(
        &mut self,
        snapshot: &InspectSnapshot,
        key: &ServerKey,
        check: crate::lsp::completed_rust_check::SavedCheck,
        scoped_files: Option<&[PathBuf]>,
        is_compiler_only: impl Fn(&StoredDiagnostic) -> bool,
    ) {
        // Saved checks can contain files outside the server's workspace. Apply
        // the folder boundary before enqueuing their rows; scoped collection
        // also intersects the saved rows with the requested paths in apply_scope.
        let accepts_file = |file: &Path| {
            (scoped_files.is_some() || file.starts_with(&snapshot.project_root))
                && accepts_diagnostics_boundary(snapshot, key, file)
        };
        let producer = (server_id(key), key.root.clone());
        self.checking_producers.remove(&producer);
        self.authoritative_empty_producers.insert(server_id(key));
        self.producers_settled = self.servers_pending.is_empty();
        self.server_ran = true;
        self.producer_notes.insert(check.note());
        for (server, file, rows) in &mut self.producer_reports {
            if server == key && check.covers(file) {
                rows.retain(|row| !is_compiler_only(&row.diagnostic));
            }
        }
        self.diagnostics.retain(|row| {
            row.producer.as_ref() != Some(key)
                || !check.covers(&row.diagnostic.file)
                || !is_compiler_only(&row.diagnostic)
        });
        if let Some(files) = scoped_files {
            for file in files
                .iter()
                .filter(|file| accepts_file(file) && check.covers(file))
            {
                self.saved_files
                    .entry(file.clone())
                    .or_default()
                    .insert(key.clone());
            }
        }
        for (file, diagnostics) in check.diagnostics {
            if !accepts_file(&file) {
                continue;
            }
            let rows = diagnostics
                .into_iter()
                .map(|diagnostic| CollectedDiagnostic {
                    diagnostic,
                    provisional: false,
                    producer: Some(key.clone()),
                })
                .collect::<Vec<_>>();
            self.saved_compiler_reports.push((key.clone(), file, rows));
        }
    }

    fn record_producer_failures(
        &mut self,
        failures: &[ApplicableServerFailure],
        project_root: &Path,
    ) {
        for failure in failures {
            let key = &failure.server_key;
            if self
                .indexing_gaps
                .contains_key(&(server_id(key), key.root.clone()))
            {
                continue;
            }
            let mut reason = if failure.server_key.kind == ServerKind::Dockerfile
                && matches!(
                    failure.result,
                    ServerAttemptResult::BinaryNotInstalled { .. }
                ) {
                "docker-language-server or docker-langserver is unavailable".to_string()
            } else {
                failure.reason()
            };
            if let Some(hint) = missing_dependency_hint(failure, project_root) {
                reason.push_str("; ");
                reason.push_str(&hint);
            }
            if failure.server_key.kind == ServerKind::Dockerfile
                && matches!(
                    failure.result,
                    ServerAttemptResult::BinaryNotInstalled { .. }
                )
            {
                reason.push_str(". Dockerfile diagnostics are unavailable. Ask the person to set up the Dockerfile language server.");
            }
            self.producer_failures_by_key
                .entry(failure.server_key.clone())
                .or_insert_with(|| reason.clone());
            self.producer_failures
                .entry(server_id(&failure.server_key))
                .or_insert(reason);
        }
    }

    fn record_unscoped_failure_files(
        &mut self,
        snapshot: &InspectSnapshot,
        scope: &JobScope,
        deadline: Option<Instant>,
        include_tests: bool,
    ) {
        let candidates =
            scoped_coverage_candidates(snapshot, scope, &snapshot.config, deadline, include_tests);
        self.scope_walk_truncated |= !candidates.walk_complete;
        for file in candidates.files {
            for key in inspect_producer_keys_for_file(snapshot, &file) {
                if self.producer_failures_by_key.contains_key(&key) {
                    self.producer_failure_files
                        .entry(key)
                        .or_default()
                        .push(file.clone());
                }
            }
        }
    }

    /// Render-time scope filter over findings. The warm collection is
    /// full-root; a scoped payload keeps only in-scope findings. Warming rows
    /// are included only after a bounded wait expires, labeled incomplete and
    /// excluded from authoritative counts.
    fn apply_scope(&mut self, scope: &JobScope) {
        self.uncertified_compiler_reports
            .retain(|row| scope_contains_canonical_file(scope, &row.diagnostic.file));
        self.producer_reports
            .retain(|(_, file, _)| scope_contains_canonical_file(scope, file));
        self.saved_compiler_reports
            .retain(|(_, file, _)| scope_contains_canonical_file(scope, file));
        self.diagnostics.retain(|diagnostic| {
            (!diagnostic.provisional || !self.indexing_gaps.is_empty())
                && scope_contains_canonical_file(scope, &diagnostic.diagnostic.file)
        });
    }

    fn record_unscoped_unverified_files(
        &mut self,
        project_root: &Path,
        files: impl IntoIterator<Item = (ServerKey, PathBuf, Option<&'static str>)>,
        sweep: Option<&ScopedSweep>,
        accepts: impl Fn(&ServerKey) -> bool,
    ) {
        for (key, file, crash) in files {
            if !accepts(&key) || !file.starts_with(project_root) {
                continue;
            }
            let (reason, cause) = if let Some(crash) = crash {
                // A failed check can replace a report collected earlier in the
                // sweep. Neither that report nor an idle server covers the file.
                self.authoritative_empty_producers.remove(&server_id(&key));
                (NO_CURRENT_DIAGNOSTIC_REPORT, crash)
            } else if sweep.is_some_and(|sweep| {
                matches!(
                    sweep.requested_reports.get(&(file.clone(), key.clone())),
                    Some(Ok(_))
                )
            }) {
                continue;
            } else {
                (
                    current_content_unverified_reason(),
                    current_content_unverified_reason(),
                )
            };
            self.scope_coverage_gaps.push(ScopedCoverageGap {
                file,
                reason,
                cause: CoverageCause::for_producer(&key, cause.into()),
            });
        }
    }

    /// Name every scoped file that no producer has authoritatively analyzed.
    /// The global `server_ran` signal is per-root, not per-file, so without
    /// this check a scoped request for a file nothing ever analyzed would
    /// render as a confident empty answer. Each named file becomes a gap row
    /// (`complete: false`) instead.
    fn record_scope_coverage_gaps(
        &mut self,
        ctx: &dyn DiagnosticsHost,
        snapshot: &InspectSnapshot,
        candidates: &[PathBuf],
        sweep: Option<&ScopedSweep>,
        batch_keys: Option<&HashSet<ServerKey>>,
    ) {
        if candidates.is_empty() {
            return;
        }
        let manager = ctx.lsp_manager();
        let active: HashSet<ServerKey> = manager.lock().active_server_keys().into_iter().collect();
        let authoritative = if self.saved_files.is_empty() {
            HashSet::new()
        } else {
            self.producer_reports
                .iter()
                .map(|(key, file, _)| (key, file))
                .collect()
        };
        let mut tsconfig_membership = TsconfigMembershipCache::new();
        let mut xcode_projects = XcodeProjectMarkers::default();
        for file in candidates {
            let mut excluded_typescript = false;
            if is_ts_js_file(file) {
                let keys = inspect_producer_keys_for_file(snapshot, file);
                if let Some(key) = keys
                    .iter()
                    .find(|key| tsconfig_membership.excludes_producer(file, key))
                {
                    let reason = "the file is excluded from diagnostics by its tsconfig";
                    self.scope_coverage_gaps.push(ScopedCoverageGap {
                        file: file.clone(),
                        reason,
                        cause: CoverageCause {
                            reason_code: Some(EXCLUDED_BY_TSCONFIG_REASON_CODE),
                            ..CoverageCause::for_producer(key, reason.into())
                        },
                    });
                    excluded_typescript = true;
                    if keys.iter().all(|key| key.kind.is_typescript()) {
                        continue;
                    }
                }
            }
            let accepts = |key: &ServerKey| {
                batch_keys.is_none_or(|keys| keys.contains(key))
                    && accepts_diagnostics_boundary(snapshot, key, file)
                    && !(excluded_typescript && key.kind.is_typescript())
            };
            let failed = manager.lock().failed_diagnostic_producer(file, accepts);
            if let Some(key) = failed {
                let reason = manager.lock().checker_crash_reason(&key, file);
                self.scope_coverage_gaps.push(ScopedCoverageGap {
                    file: file.clone(),
                    reason: NO_CURRENT_DIAGNOSTIC_REPORT,
                    cause: CoverageCause::for_producer(&key, reason.into()),
                });
                continue;
            }
            if self.saved_files.contains_key(file) {
                let gaps = self.saved_file_gaps(
                    snapshot,
                    file,
                    sweep,
                    &manager,
                    &active,
                    &authoritative,
                    batch_keys,
                );
                self.scope_coverage_gaps.extend(gaps);
                continue;
            }
            let coverage =
                scoped_file_coverage(ctx, snapshot, file, batch_keys, excluded_typescript);
            let requested = sweep
                .map(|sweep| {
                    sweep
                        .requested_reports
                        .iter()
                        .filter(|((requested, key), _)| {
                            requested == file && !(excluded_typescript && key.kind.is_typescript())
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if !requested.is_empty() {
                for ((_, key), result) in requested {
                    if let Err(reason) = result {
                        self.scope_coverage_gaps.push(ScopedCoverageGap {
                            file: file.clone(),
                            reason: UNANSWERED_DIAGNOSTICS_REQUEST,
                            cause: CoverageCause {
                                producer: Some(server_id(key)),
                                root: Some(key.root.clone()),
                                reason: reason.clone(),
                                reason_code: None,
                            },
                        });
                    }
                }
                // A successful explicit answer certifies this file even if its
                // last push was empty, partial, or has not arrived yet. Every
                // failed producer still leaves a coverage gap for this file.
                continue;
            }
            // A report published while `cargo check` was still running lacks
            // the compiler's errors, so it cannot certify the file.
            let checking = sweep.and_then(|sweep| {
                inspect_producer_keys_for_file(snapshot, file)
                    .into_iter()
                    .find(|key| sweep.still_checking.contains(key))
            });
            if let Some(key) = checking {
                self.scope_coverage_gaps.push(ScopedCoverageGap {
                    file: file.clone(),
                    reason: "the reporting LSP server has not finished checking this file",
                    cause: CoverageCause {
                        producer: Some(server_id(&key)),
                        root: Some(key.root.clone()),
                        reason: {
                            let reason = manager.lock().rust_check_running_reason(&key);
                            if reason == RUST_CHECK_RUNNING_REASON {
                                still_checking_reason()
                            } else {
                                reason
                            }
                        },
                        reason_code: None,
                    },
                });
                continue;
            }
            // Rust pushes in pull mode carry only compiler results, and
            // TypeScript pushes can carry only syntax results. Neither answers
            // a failed explicit request. Python likewise cannot substitute a
            // cached pre-open certificate for an unanswered new open.
            if let Some((key, reason)) =
                sweep
                    .and_then(|sweep| sweep.unanswered.get(file))
                    .filter(|(key, reason)| {
                        matches!(key.kind, ServerKind::Rust | ServerKind::TypeScript(_))
                            || reason.starts_with("analysis_progress_pending:")
                            || manager.lock().analysis_progress_authority(key).is_some()
                    })
            {
                self.scope_coverage_gaps.push(ScopedCoverageGap {
                    file: file.clone(),
                    reason: UNANSWERED_DIAGNOSTICS_REQUEST,
                    cause: CoverageCause {
                        producer: Some(server_id(key)),
                        root: Some(key.root.clone()),
                        reason: reason.clone(),
                        reason_code: None,
                    },
                });
                continue;
            }
            if !matches!(
                coverage,
                ScopedFileCoverage::Covered | ScopedFileCoverage::NoProducer
            ) && manager
                .lock()
                .unverified_diagnostic_file(file)
                .is_some_and(|key| accepts(&key))
            {
                self.scope_coverage_gaps.push(ScopedCoverageGap {
                    file: file.clone(),
                    reason: current_content_unverified_reason(),
                    cause: sweep
                        .and_then(|sweep| sweep_cause(sweep, file))
                        .unwrap_or_else(|| {
                            CoverageCause::unattributed(current_content_unverified_reason())
                        }),
                });
                continue;
            }
            let reason = match coverage {
                ScopedFileCoverage::Covered => continue,
                ScopedFileCoverage::NoProducer => NO_DIAGNOSTICS_PRODUCER_REASON,
                ScopedFileCoverage::NoReport => NO_CURRENT_DIAGNOSTIC_REPORT,
                ScopedFileCoverage::Warming => {
                    "the reporting LSP server has not reached quiescence yet"
                }
            };
            let cause = if coverage == ScopedFileCoverage::NoProducer {
                CoverageCause::unattributed(reason)
            } else {
                sweep
                    .and_then(|sweep| sweep_cause(sweep, file))
                    .or_else(|| {
                        self.uncovered_file_cause(
                            ctx,
                            snapshot,
                            &active,
                            file,
                            batch_keys,
                            excluded_typescript,
                            &mut xcode_projects,
                        )
                    })
                    .unwrap_or_else(|| CoverageCause::unattributed(reason))
            };
            self.scope_coverage_gaps.push(ScopedCoverageGap {
                file: file.clone(),
                reason,
                cause,
            });
        }
    }

    fn saved_file_gaps(
        &self,
        snapshot: &InspectSnapshot,
        file: &PathBuf,
        sweep: Option<&ScopedSweep>,
        manager: &parking_lot::Mutex<crate::lsp::manager::LspManager>,
        active: &HashSet<ServerKey>,
        authoritative: &HashSet<(&ServerKey, &PathBuf)>,
        batch_keys: Option<&HashSet<ServerKey>>,
    ) -> Vec<ScopedCoverageGap> {
        let covered = &self.saved_files[file];
        inspect_producer_keys_for_file(snapshot, file)
            .into_iter()
            .filter(|key| batch_keys.is_none_or(|keys| keys.contains(key)))
            .filter_map(|key| {
                let requested = sweep
                    .and_then(|sweep| sweep.requested_reports.get(&(file.clone(), key.clone())));
                let failed_pull = key.kind == ServerKind::Rust
                    && sweep.is_some_and(|sweep| sweep.failed_rust_pulls.contains(file));
                let (reason, cause) = match requested {
                    Some(Ok(_)) => return None,
                    Some(Err(reason)) => (
                        UNANSWERED_DIAGNOSTICS_REQUEST,
                        CoverageCause::for_producer(&key, reason.clone()),
                    ),
                    None if !failed_pull
                        && if covered.contains(&key) {
                            manager.lock().has_current_native_rust_report(&key, file)
                        } else {
                            authoritative.contains(&(&key, file))
                        } =>
                    {
                        return None
                    }
                    None => {
                        let swept = sweep
                            .and_then(|sweep| sweep_cause(sweep, file))
                            .filter(|cause| cause.matches_producer(&key));
                        let cause = swept.unwrap_or_else(|| {
                            self.keyed_coverage_cause(&manager.lock(), active, &key).1
                        });
                        let reason = if failed_pull {
                            UNANSWERED_DIAGNOSTICS_REQUEST
                        } else {
                            NO_CURRENT_DIAGNOSTIC_REPORT
                        };
                        (reason, cause)
                    }
                };
                Some(ScopedCoverageGap {
                    file: file.clone(),
                    reason,
                    cause,
                })
            })
            .collect()
    }

    /// Attribute a file with no authoritative report to the most informative
    /// state among the producers registered for it: a recorded failure (which
    /// names a missing binary, missing dependencies, or a crash), then an
    /// unfinished initial analysis, then a running server that never reported
    /// on the file, then a server that is not running, then a missing root
    /// marker. Ties keep registry order.
    fn uncovered_file_cause(
        &self,
        ctx: &dyn DiagnosticsHost,
        snapshot: &InspectSnapshot,
        active: &HashSet<ServerKey>,
        file: &Path,
        batch_keys: Option<&HashSet<ServerKey>>,
        excluded_typescript: bool,
        xcode_projects: &mut XcodeProjectMarkers,
    ) -> Option<CoverageCause> {
        let config = &snapshot.config;
        let project_root = config
            .project_root
            .as_deref()
            .unwrap_or(&snapshot.project_root);
        let servers = servers_for_file(file, config);
        if let Some(server) = servers.first().filter(|_| {
            snapshot.diagnostics_project_folder(file).is_none()
                && servers
                    .iter()
                    .all(|server| server.kind.is_project_bounded())
        }) {
            return Some(CoverageCause {
                producer: Some(server.kind.id_str().to_string()),
                root: None,
                reason: OUTSIDE_PROJECT_REASON.to_string(),
                reason_code: Some(OUTSIDE_PROJECT_REASON_CODE),
            });
        }
        let manager = ctx.lsp_manager();
        let mut best: Option<(u8, CoverageCause)> = None;
        for def in servers {
            if excluded_typescript && def.kind.is_typescript() {
                continue;
            }
            let producer = def.kind.id_str().to_string();
            let root = def.workspace_root_with_approved_folders(
                file,
                Some(project_root),
                &snapshot.approved_project_folders,
                crate::lsp::roots::RootPathMode::Resolve,
            );
            let (rank, reason, reason_code) = match &root {
                None if def.kind == ServerKind::SourceKit
                    && def
                        .root_markers
                        .iter()
                        .any(|marker| marker == "Package.swift")
                    && snapshot
                        .diagnostics_project_folder(file)
                        .is_some_and(|boundary| xcode_projects.matches(file, &boundary)) =>
                {
                    (
                        4,
                        XCODE_PROJECT_ONLY_REASON.to_string(),
                        Some(XCODE_PROJECT_ONLY_REASON_CODE),
                    )
                }
                None => (
                    4,
                    format!(
                        "no workspace root marker found (looked for {})",
                        def.root_markers.join(", ")
                    ),
                    None,
                ),
                Some(root) => {
                    let key = ServerKey {
                        kind: def.kind.clone(),
                        root: root.clone(),
                    };
                    if batch_keys.is_some_and(|keys| !keys.contains(&key)) {
                        continue;
                    }
                    let (rank, cause) = self.keyed_coverage_cause(&manager.lock(), active, &key);
                    (rank, cause.reason, cause.reason_code)
                }
            };
            if best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank) {
                best = Some((
                    rank,
                    CoverageCause {
                        producer: Some(producer),
                        root,
                        reason,
                        reason_code,
                    },
                ));
            }
        }
        best.map(|(_, cause)| cause)
    }

    fn keyed_coverage_cause(
        &self,
        lsp: &crate::lsp::manager::LspManager,
        active: &HashSet<ServerKey>,
        key: &ServerKey,
    ) -> (u8, CoverageCause) {
        let (rank, reason) = if let Some(failure) = self
            .producer_failures_by_key
            .get(key)
            .map(String::as_str)
            .or_else(|| lsp.producer_failure(key))
        {
            (0, failure.to_owned())
        } else if lsp.server_is_warming(key) {
            (
                1,
                self.indexing_gaps
                    .get(&(server_id(key), key.root.clone()))
                    .cloned()
                    .unwrap_or_else(|| {
                        "still indexing: the server has not finished its initial analysis"
                            .to_owned()
                    }),
            )
        } else if active.contains(key) {
            (2, RUNNING_WITHOUT_REPORT.to_owned())
        } else {
            (
                3,
                "the server is not running for this workspace root".to_owned(),
            )
        };
        (rank, CoverageCause::for_producer(key, reason))
    }

    #[cfg(test)]
    fn is_complete(&self) -> bool {
        self.is_reportable()
            && self.producer_failures.is_empty()
            && self.scope_coverage_gaps.is_empty()
            && !self.scope_walk_truncated
            && self.checking_producers.is_empty()
    }

    /// Whether collection can return a payload after the producer wait.
    /// Missing reports and unfinished checks are carried as named gaps, not
    /// inferred to be clean from settlement. An unverified file is reportable
    /// even if no live producer remains, but its counts stay unknown.
    fn is_reportable(&self) -> bool {
        self.servers_pending.is_empty()
            && (self.server_ran
                || self.applicability_is_empty
                || !self.producer_failures.is_empty()
                || !self.scope_coverage_gaps.is_empty()
                || self.producers_settled)
            && (self.producers_settled
                || self
                    .diagnostics
                    .iter()
                    .all(|diagnostic| !diagnostic.provisional))
    }

    fn into_payload(mut self, snapshot: &InspectSnapshot) -> Value {
        // Provisional rows, collected while the server was still warming up, explain a timed-out wait. Saved compiler rows still
        // explain the compiler result when a native pull left the file unknown.
        // Neither certifies the totals for an uncovered file.
        self.diagnostics.retain(|diagnostic| {
            !diagnostic.provisional
                || !self.indexing_gaps.is_empty()
                || diagnostic.producer.as_ref().is_some_and(|key| {
                    self.saved_files
                        .get(&diagnostic.diagnostic.file)
                        .is_some_and(|keys| keys.contains(key))
                })
        });
        self.diagnostics
            .append(&mut self.uncertified_compiler_reports);
        for (key, file, rows) in self.saved_compiler_reports.drain(..) {
            self.diagnostics.extend(rows.iter().cloned());
            if let Some((_, _, current)) = self
                .producer_reports
                .iter_mut()
                .find(|(server, path, _)| server == &key && path == &file)
            {
                for row in rows {
                    if !current
                        .iter()
                        .any(|existing| existing.diagnostic == row.diagnostic)
                    {
                        current.push(row);
                    }
                }
            } else {
                self.producer_reports.push((key, file, rows));
            }
        }
        self.sort_and_dedup();
        let (errors, warnings, info, hints) = severity_counts(&self.diagnostics);
        let items = self
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic_item(snapshot, diagnostic))
            .collect::<Vec<_>>();

        let mut payload = serde_json::json!({
            "errors": errors,
            "warnings": warnings,
            "info": info,
            "hints": hints,
            "items": items,
        });

        let mut by_producer: BTreeMap<String, Vec<CollectedDiagnostic>> = BTreeMap::new();
        for producer in self.authoritative_empty_producers {
            by_producer.entry(producer).or_default();
        }
        for (producer, _, diagnostics) in self.producer_reports {
            let producer = server_id(&producer);
            if !self.producer_failures.contains_key(&producer) {
                by_producer.entry(producer).or_default().extend(diagnostics);
            }
        }
        payload["by_producer"] = Value::Object(by_producer.into_iter().map(|(producer, diagnostics)| {
            let (errors, warnings, info, hints) = severity_counts(&diagnostics);
            (producer, serde_json::json!({"errors": errors, "warnings": warnings, "info": info, "hints": hints}))
        }).collect());

        if !self.producer_notes.is_empty() {
            payload["notes"] = serde_json::json!(self.producer_notes);
        }
        let mut failures = self.producer_failures_by_key.iter().collect::<Vec<_>>();
        failures.sort_by(|(left, _), (right, _)| {
            (left.kind.id_str(), &left.root).cmp(&(right.kind.id_str(), &right.root))
        });
        let mut gaps: Vec<Value> = self.cargo_disabled_producers.iter().map(|(producer, root)| {
            serde_json::json!({
                "kind": "cargo_check_disabled_for_worker",
                "reason_code": "cargo_check_disabled_for_worker",
                "producer": producer,
                "root": display_root(snapshot, root),
                "reason": "cargo_check_disabled_for_worker: compile diagnostics are rust-analyzer-only for this session",
                "suggestion": "Run cargo check via runon: \"linux,4c\" for compiler diagnostics.",
            })
        }).collect();
        gaps.extend(
            failures
                .into_iter()
                .map(|(server, reason)| {
                    let mut gap = serde_json::json!({
                        "kind": "failed_producer",
                        "producer": server_id(server),
                        "root": display_root(snapshot, &server.root),
                        "reason": reason,
                    });
                    if let Some(files) = self.producer_failure_files.get(server) {
                        gap["affected_files"] = serde_json::json!(files
                            .iter()
                            .map(|file| display_path(snapshot, file))
                            .collect::<Vec<_>>());
                    }
                    gap
                })
                .collect::<Vec<_>>(),
        );
        // A failure recorded only under its server id (not under a server
        // key) has no workspace root; it still becomes a gap row, without
        // a root.
        gaps.extend(
            self.producer_failures
                .iter()
                .filter(|(producer, _)| {
                    !self
                        .producer_failures_by_key
                        .keys()
                        .any(|server| server.kind.id_str() == producer.as_str())
                })
                .map(|(producer, reason)| {
                    serde_json::json!({
                        "kind": "failed_producer",
                        "producer": producer,
                        "reason": reason,
                    })
                }),
        );
        let mut tsconfig_exclusions = HashSet::new();
        gaps.extend(self.scope_coverage_gaps.iter().filter(|gap| {
            gap.cause.reason_code != Some(EXCLUDED_BY_TSCONFIG_REASON_CODE)
                || tsconfig_exclusions.insert(&gap.file)
        }).map(|gap| {
            let mut row = serde_json::json!({
                "kind": "uncovered_file",
                "file": display_path(snapshot, &gap.file),
                "reason": if gap.file.starts_with(&snapshot.project_root) {
                    gap.reason.to_string()
                } else {
                    format!("outside_project_root_unverified: {}", gap.reason)
                },
                "cause": {
                    "producer": gap.cause.producer,
                    "root": gap.cause.root.as_deref().map(|root| display_root(snapshot, root)),
                    "reason": gap.cause.reason,
                },
            });
            if let Some(code) = gap.cause.reason_code {
                row["cause"]["reason_code"] = code.into();
            } else if gap.reason == NO_DIAGNOSTICS_PRODUCER_REASON {
                let language = aft_base::lang_id::language_by_extension(&gap.file)
                    .map(language_name)
                    .unwrap_or_else(|| {
                        language_id_for_extension(
                            gap.file
                                .extension()
                                .and_then(|ext| ext.to_str())
                                .unwrap_or_default(),
                        )
                    });
                row["cause"]["reason_code"] = UNSUPPORTED_DIAGNOSTICS_REASON_CODE.into();
                row["cause"]["language"] = language.into();
            }
            row
        }));
        if self.scope_walk_truncated {
            gaps.push(scope_walk_gap());
        }
        for (producer, root) in self.servers_pending {
            let reason = self
                .indexing_gaps
                .get(&(producer.clone(), root.clone()))
                .map(String::as_str)
                .unwrap_or("producer has not settled");
            gaps.push(serde_json::json!({
                "kind": "failed_producer", "producer": producer,
                "root": display_root(snapshot, &root),
                "reason": reason,
            }));
        }
        for (producer, root) in self.checking_producers {
            gaps.push(serde_json::json!({
                "kind": "checking_producer",
                "producer": producer,
                "root": display_root(snapshot, &root),
                "reason": self.checking_reasons.get(&(producer.clone(), root.clone())).map(String::as_str).unwrap_or(RUST_CHECK_RUNNING_REASON),
            }));
        }
        if !gaps.is_empty() {
            for gap in &gaps {
                if let Some(producer) = gap["producer"].as_str() {
                    payload["by_producer"][producer] = serde_json::json!({
                        "errors": null, "warnings": null, "info": null, "hints": null,
                    });
                }
            }
            // Aggregate totals cannot certify a scope with missing producer results.
            // Answering producers retain their numeric counts in by_producer.
            for key in ["errors", "warnings", "info", "hints"] {
                payload[key] = Value::Null;
            }
            payload["complete"] = Value::Bool(false);
            payload["gaps"] = Value::Array(gaps);
        }
        if !self.not_applicable.is_empty() {
            payload["not_applicable"] = Value::Array(
                self.not_applicable
                    .iter()
                    .map(|(producer, reason)| {
                        serde_json::json!({ "producer": producer, "reason": reason })
                    })
                    .collect(),
            );
        }
        for (producer, root, rule) in self.producer_authority {
            let authority = &mut payload["by_producer"][&producer]["authority"];
            if !authority.is_array() {
                *authority = serde_json::json!([]);
            }
            authority.as_array_mut().unwrap().push(serde_json::json!({
                "root": display_root(snapshot, &root), "rule": rule, "no_progress_grace_ms": if rule == "document_pull" { 0 } else { 2000 },
            }));
        }
        payload
    }

    fn sort_and_dedup(&mut self) {
        self.diagnostics.sort_by(|left, right| {
            left.diagnostic
                .file
                .cmp(&right.diagnostic.file)
                .then(left.diagnostic.line.cmp(&right.diagnostic.line))
                .then(left.diagnostic.column.cmp(&right.diagnostic.column))
                .then(left.diagnostic.end_line.cmp(&right.diagnostic.end_line))
                .then(left.diagnostic.end_column.cmp(&right.diagnostic.end_column))
                .then(left.diagnostic.severity.as_str().cmp(right.diagnostic.severity.as_str()))
                .then(left.diagnostic.message.cmp(&right.diagnostic.message))
                .then(left.diagnostic.source.cmp(&right.diagnostic.source))
                // Prefer an authoritative copy when multiple servers report the
                // same diagnostic, so detail rows do not retain a warming tag.
                .then(left.provisional.cmp(&right.provisional))
        });
        self.diagnostics.dedup_by(|left, right| {
            left.diagnostic.file == right.diagnostic.file
                && left.diagnostic.line == right.diagnostic.line
                && left.diagnostic.column == right.diagnostic.column
                && left.diagnostic.end_line == right.diagnostic.end_line
                && left.diagnostic.end_column == right.diagnostic.end_column
                && left.diagnostic.severity == right.diagnostic.severity
                && left.diagnostic.message == right.diagnostic.message
                && left.diagnostic.source == right.diagnostic.source
        });
    }
}

fn scope_contains_canonical_file(scope: &JobScope, file: &Path) -> bool {
    if scope.roots().is_empty() {
        return scope.contains(file);
    }
    let file = crate::path_identity::canonicalize_normalized(file);
    scope.roots().iter().any(|root| {
        let root = crate::path_identity::canonicalize_normalized(root);
        file.starts_with(&root)
    }) && !scope.denies(&file)
}

fn severity_counts(diagnostics: &[CollectedDiagnostic]) -> (usize, usize, usize, usize) {
    severity_counts_filtered(diagnostics, |diagnostic| !diagnostic.provisional)
}

fn severity_counts_filtered(
    diagnostics: &[CollectedDiagnostic],
    include: impl Fn(&CollectedDiagnostic) -> bool,
) -> (usize, usize, usize, usize) {
    let mut errors = 0;
    let mut warnings = 0;
    let mut info = 0;
    let mut hints = 0;

    for diagnostic in diagnostics {
        if !include(diagnostic)
            || crate::lsp::environmental::is_environmental_diagnostic(&diagnostic.diagnostic)
        {
            continue;
        }
        match diagnostic.diagnostic.severity {
            DiagnosticSeverity::Error => errors += 1,
            DiagnosticSeverity::Warning => warnings += 1,
            DiagnosticSeverity::Information => info += 1,
            DiagnosticSeverity::Hint => hints += 1,
        }
    }

    (errors, warnings, info, hints)
}

/// Detail-row message for `aft_inspect` items (file:line:col severity message).
/// Environmental and warming diagnostics are tagged so summary counts and
/// listed rows explain why a row is excluded from authoritative totals.
fn diagnostic_detail_message(diagnostic: &CollectedDiagnostic) -> String {
    let mut message = diagnostic.diagnostic.message.clone();
    if crate::lsp::environmental::is_environmental_diagnostic(&diagnostic.diagnostic) {
        message.push_str(" [environmental]");
    }
    if diagnostic.provisional {
        message.push_str(" (analyzer warming)");
    }
    message
}

fn diagnostic_item(snapshot: &InspectSnapshot, diagnostic: &CollectedDiagnostic) -> Value {
    serde_json::json!({
        "file": display_path(snapshot, &diagnostic.diagnostic.file),
        "line": diagnostic.diagnostic.line,
        "column": diagnostic.diagnostic.column,
        "severity": diagnostic.diagnostic.severity.as_str(),
        "message": diagnostic_detail_message(diagnostic),
        "source": diagnostic.diagnostic.source.as_deref().unwrap_or("lsp"),
        "complete": !diagnostic.provisional,
    })
}

fn display_path(snapshot: &InspectSnapshot, path: &Path) -> String {
    path.strip_prefix(&snapshot.project_root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// A workspace root relative to the project, with `.` for the project root
/// itself so the rendered cause never shows an empty root name.
fn display_root(snapshot: &InspectSnapshot, root: &Path) -> String {
    let display = display_path(snapshot, root);
    if display.is_empty() {
        ".".to_string()
    } else {
        display
    }
}

/// Why a running server has no report for a scoped file. Only files a server
/// has analyzed are covered; the nonblocking inspect path reads what servers
/// already published and never opens files, and some servers (TypeScript
/// and rust-analyzer among them) publish only for files that were opened.
const RUNNING_WITHOUT_REPORT: &str = "running, but has not published diagnostics for these files; \
     only files a server already analyzed are covered (a blocking scoped aft_inspect opens them)";

const UNANSWERED_DIAGNOSTICS_REQUEST: &str =
    "the reporting LSP server has not answered the diagnostics request for this file";

/// The cause the scoped sweep recorded for an uncovered file: past the file
/// cap, or opened without a report before the budget ran out.
fn sweep_cause(sweep: &ScopedSweep, file: &Path) -> Option<CoverageCause> {
    if let Some(key) = sweep.not_examined.get(file) {
        return Some(CoverageCause {
            producer: Some(server_id(key)),
            root: Some(key.root.clone()),
            reason: format!(
                "not examined: a scoped inspect opens at most {SCOPED_SWEEP_FILE_CAP} files; narrow the scope"
            ),
            reason_code: None,
        });
    }
    sweep
        .unanswered
        .get(file)
        .map(|(key, reason)| CoverageCause {
            producer: Some(server_id(key)),
            root: Some(key.root.clone()),
            reason: reason.clone(),
            reason_code: None,
        })
}

/// Name uninstalled project dependencies as the reason a Node-based server's
/// binary could not be found. The binary resolver looks in
/// `node_modules/.bin` of the server root and of the project root, so when
/// the workspace has a `package.json` but no `node_modules` anywhere between
/// those two directories, installing dependencies is the likely remedy. This
/// is what a fresh git worktree looks like before its first install.
fn missing_dependency_hint(
    failure: &ApplicableServerFailure,
    project_root: &Path,
) -> Option<String> {
    if !matches!(
        failure.result,
        ServerAttemptResult::BinaryNotInstalled { .. }
    ) {
        return None;
    }
    // Only servers a JavaScript project normally installs as its own
    // dependencies; a missing rust-analyzer or bash-language-server in a
    // directory that also has a `package.json` is not an install problem.
    let node_package_server = matches!(
        failure.server_key.kind,
        ServerKind::TypeScript(_)
            | ServerKind::Biome
            | ServerKind::Oxlint
            | ServerKind::Vue
            | ServerKind::Astro
            | ServerKind::Svelte
            | ServerKind::Prisma
    );
    if !node_package_server {
        return None;
    }
    let root = &failure.server_key.root;
    let mut has_manifest = false;
    for dir in root.ancestors() {
        if dir.join("node_modules").is_dir() {
            return None;
        }
        has_manifest |= dir.join("package.json").is_file();
        if dir == project_root || !dir.starts_with(project_root) {
            break;
        }
    }
    has_manifest.then(|| {
        let display = root
            .strip_prefix(project_root)
            .ok()
            .map(|relative| relative.to_string_lossy().replace('\\', "/"))
            .filter(|relative| !relative.is_empty())
            .unwrap_or_else(|| ".".to_string());
        format!(
            "no node_modules in {display}: the project's dependencies are not installed; run your package manager's install"
        )
    })
}

fn server_id(key: &ServerKey) -> String {
    key.kind.id_str().to_string()
}

fn warm_diagnostics_refresh_files(
    lsp: &LspManager,
    warm_files: &[PathBuf],
    saved: &HashMap<ServerKey, SavedCheck>,
) -> Vec<PathBuf> {
    warm_files
        .iter()
        .filter(|file| {
            !lsp.has_diagnostic_report_for_file(file)
                || saved.iter().any(|(key, check)| {
                    check.covers(file)
                        && lsp.server_supports_pull_for_file(key, file)
                        && !lsp.has_current_native_rust_report(key, file)
                })
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod payload_count_tests {
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};
    use std::time::Instant;

    use super::{
        inspect_request_timeout, missing_dependency_hint, CollectedDiagnostic, CoverageCause,
        DiagnosticsCollection, ScopedCoverageGap,
    };
    use crate::config::Config;
    use crate::inspect::job::{InspectSnapshot, JobScope};
    use crate::lsp::diagnostics::{DiagnosticSeverity, StoredDiagnostic};
    use crate::lsp::manager::{ApplicableServerFailure, ServerAttemptResult};
    use crate::lsp::registry::ServerKind;
    use crate::lsp::roots::ServerKey;
    use crate::parser::SymbolCache;
    use std::path::Path;

    fn snapshot() -> InspectSnapshot {
        InspectSnapshot::new(
            PathBuf::from("/repo"),
            PathBuf::from("/repo/.aft"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        )
    }

    fn collection() -> DiagnosticsCollection {
        DiagnosticsCollection {
            diagnostics: vec![CollectedDiagnostic {
                diagnostic: StoredDiagnostic {
                    file: PathBuf::from("/repo/src/main.rs"),
                    line: 1,
                    column: 1,
                    end_line: 1,
                    end_column: 2,
                    severity: DiagnosticSeverity::Error,
                    message: "verified result".into(),
                    code: None,
                    source: None,
                },
                provisional: false,
                producer: None,
            }],
            server_ran: true,
            ..DiagnosticsCollection::default()
        }
    }

    #[test]
    fn unscoped_failed_check_takes_precedence_over_the_sweeps_earlier_success() {
        let snapshot = snapshot();
        let key = ServerKey {
            kind: ServerKind::Python,
            root: snapshot.project_root.clone(),
        };
        let broken = snapshot.project_root.join("broken.py");
        let stale = snapshot.project_root.join("stale.py");
        let mut sweep = super::ScopedSweep::default();
        for file in [&broken, &stale] {
            sweep
                .requested_reports
                .insert((file.clone(), key.clone()), Ok(Vec::new()));
        }
        let mut collection = DiagnosticsCollection::default();
        collection
            .authoritative_empty_producers
            .insert("python".into());
        collection.record_unscoped_unverified_files(
            &snapshot.project_root,
            [
                (
                    key.clone(),
                    broken,
                    Some(crate::lsp::manager::checker_crash_restart::CHECKER_CRASHED_REASON),
                ),
                (key, stale, None),
            ],
            Some(&sweep),
            |_| true,
        );

        let report = collection.into_payload(&snapshot);
        let gaps = report["gaps"].as_array().expect("diagnostic gaps");
        assert_eq!(gaps.len(), 1, "{report:#}");
        assert_eq!(gaps[0]["file"], "broken.py", "{report:#}");
        assert_eq!(
            gaps[0]["cause"]["reason"],
            crate::lsp::manager::checker_crash_restart::CHECKER_CRASHED_REASON,
            "{report:#}"
        );
        assert_eq!(report["complete"], false, "{report:#}");
        assert!(
            report["by_producer"]["python"]["errors"].is_null(),
            "{report:#}"
        );
    }

    #[test]
    fn scoped_coverage_marks_only_files_without_applicable_producers_unsupported() {
        let ctx = crate::inspect::test_support::DiagnosticsFixture::default();
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft"),
            Arc::new(Config {
                disabled_lsp: ["yaml".into()].into(),
                ..Config::default()
            }),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        std::fs::create_dir(root.join(".git")).unwrap();
        let fixtures = [
            ("data.json", "{}", Some("json")),
            ("data.yaml", "key: value", Some("yaml")),
            (
                "index.html",
                "<!doctype html><title>Example</title>",
                Some("html"),
            ),
            ("notes.txt", "notes", Some("plaintext")),
            ("main.py", "x = 1", None),
        ];
        let files = fixtures.map(|(file, text, _)| {
            let path = root.join(file);
            std::fs::write(&path, text).unwrap();
            path
        });
        let mut collection = DiagnosticsCollection::default();
        collection.record_scope_coverage_gaps(&ctx, &snapshot, &files, None, None);
        let report = collection.into_payload(&snapshot);
        let gaps = report["gaps"].as_array().expect("scoped gaps");
        for (file, _, language) in fixtures {
            let cause = &gaps.iter().find(|gap| gap["file"] == file).unwrap()["cause"];
            assert_eq!(cause["language"].as_str(), language, "{report:#}");
            assert_eq!(
                cause["reason_code"].as_str(),
                language.map(|_| "language_unsupported"),
                "{report:#}"
            );
        }
    }

    #[test]
    fn configured_diagnostics_deadline_is_the_whole_request_budget() {
        let config = Config {
            inspect: crate::config::InspectConfig {
                diagnostics_timeout_ms: 15_000,
                ..crate::config::InspectConfig::default()
            },
            ..Config::default()
        };

        assert_eq!(
            inspect_request_timeout(&config),
            std::time::Duration::from_millis(15_000)
        );
    }

    fn saved_rust_fixture() -> (tempfile::TempDir, InspectSnapshot, PathBuf, [ServerKey; 2]) {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let file = root.join("src/lib.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "pub fn f() {}\n").unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'fixture'\nversion = '0.1.0'\n",
        )
        .unwrap();
        std::fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
        std::fs::write(root.join("lint.toml"), "").unwrap();
        let config = Config {
            lsp_servers: vec![crate::config::UserServerDef {
                id: "custom-lint".into(),
                extensions: vec!["rs".into()],
                binary: "not-started-by-this-test".into(),
                root_markers: vec!["lint.toml".into()],
                ..Default::default()
            }],
            ..Default::default()
        };
        let keys =
            [ServerKind::Rust, ServerKind::Custom("custom-lint".into())].map(|kind| ServerKey {
                kind,
                root: root.clone(),
            });
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft"),
            Arc::new(config),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        (temp, snapshot, file, keys)
    }

    #[test]
    fn diagnostic_authority_saved_rust_check_replaces_only_its_producer_rows_and_gaps() {
        let (_temp, snapshot, file, [rust, custom]) = saved_rust_fixture();
        let ctx = super::super::test_support::DiagnosticsFixture::default();
        let other_rust = ServerKey {
            kind: ServerKind::Rust,
            root: rust.root.join("other"),
        };
        for (key, message) in [
            (&rust, "replaced compiler error"),
            (&custom, "custom lint error"),
            (&other_rust, "other workspace error"),
        ] {
            let mut diagnostic = collection().diagnostics.remove(0).diagnostic;
            diagnostic.file = file.clone();
            diagnostic.message = message.into();
            let mut lsp = ctx.lsp();
            let store = lsp.diagnostics_store_mut_for_test();
            store.publish(key.clone(), file.clone(), vec![diagnostic]);
            store.certify_content(key, &file, crate::lsp::document::file_content_hash(&file));
        }
        let mut collected =
            super::collect_warm_working_set(&ctx, &snapshot, &[], None, None, None, &[]);
        assert_eq!(collected.diagnostics.len(), 3);
        for key in [&rust, &custom, &other_rust] {
            collected.scope_coverage_gaps.push(ScopedCoverageGap {
                file: file.clone(),
                reason: super::current_content_unverified_reason(),
                cause: CoverageCause {
                    producer: Some(super::server_id(key)),
                    root: Some(key.root.clone()),
                    reason: super::current_content_unverified_reason().into(),
                    reason_code: None,
                },
            });
        }
        let check = crate::lsp::completed_rust_check::SavedCheck::fixture(&rust.root);
        assert!(check.covers(&file));
        collected.apply_saved_check(&snapshot, &rust, check, None, |row| {
            row.message == "replaced compiler error"
        });

        let payload = collected.into_payload(&snapshot);
        let messages: Vec<_> = payload["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["message"].as_str().unwrap())
            .collect();
        assert_eq!(
            messages,
            ["custom lint error", "other workspace error"],
            "{payload:#}"
        );
        assert_eq!(
            payload["by_producer"]["custom-lint"]["errors"], 1,
            "{payload:#}"
        );
        assert_eq!(payload["by_producer"]["rust"]["errors"], 1, "{payload:#}");
        let gaps = payload["gaps"].as_array().unwrap();
        assert_eq!(gaps.len(), 3, "{payload:#}");
        assert_eq!(gaps[0]["cause"]["producer"], "rust");
        assert_eq!(gaps[1]["cause"]["producer"], "custom-lint");
        assert_eq!(gaps[2]["cause"]["root"], "other");
    }

    #[test]
    fn saved_compiler_rows_respect_the_file_boundary_even_for_a_local_producer() {
        let (_temp, mut snapshot, local, [rust, _]) = saved_rust_fixture();
        let approved = tempfile::tempdir().unwrap();
        let external_root = crate::path_identity::canonicalize_normalized(approved.path());
        let external = external_root.join("external.rs");
        std::fs::write(&external, "pub fn external() {}\n").unwrap();
        snapshot.approved_project_folders.push(external_root);

        let mut check = crate::lsp::completed_rust_check::SavedCheck::fixture(&rust.root);
        let mut diagnostic = collection().diagnostics.remove(0).diagnostic;
        for file in [&local, &external] {
            diagnostic.file = file.clone();
            check
                .diagnostics
                .insert(file.clone(), vec![diagnostic.clone()]);
        }

        let scoped = [local, external];
        for selected in [None, Some(scoped.as_slice())] {
            let mut collected = DiagnosticsCollection::default();
            collected.apply_saved_check(&snapshot, &rust, check.clone(), selected, |_| false);
            let payload = collected.into_payload(&snapshot);
            assert_eq!(payload["items"].as_array().unwrap().len(), 1, "{payload:#}");
            assert_eq!(payload["items"][0]["file"], "src/lib.rs", "{payload:#}");
            assert_eq!(payload["errors"], 1, "{payload:#}");
            assert_eq!(payload["by_producer"]["rust"]["errors"], 1, "{payload:#}");
        }
    }

    #[test]
    fn saved_compiler_snapshot_does_not_replace_native_rust_rows_or_cover_missing_native_reports() {
        let (_temp, snapshot, file, [rust, _]) = saved_rust_fixture();
        let ctx = super::super::test_support::DiagnosticsFixture::default();
        let check = crate::lsp::completed_rust_check::SavedCheck::fixture(&rust.root);
        assert!(check.covers(&file));
        let mut diagnostic = collection().diagnostics.remove(0).diagnostic;
        diagnostic.file = file.clone();
        diagnostic.message = "live native Rust diagnostic".into();
        {
            let mut lsp = ctx.lsp();
            let store = lsp.diagnostics_store_mut_for_test();
            store.publish(rust.clone(), file.clone(), vec![diagnostic]);
            store.certify_content(&rust, &file, crate::lsp::document::file_content_hash(&file));
        }
        let mut collected =
            super::collect_warm_working_set(&ctx, &snapshot, &[], None, None, None, &[]);
        assert_eq!(collected.diagnostics.len(), 1);
        collected.scope_coverage_gaps.push(ScopedCoverageGap {
            file: file.clone(),
            reason: super::current_content_unverified_reason(),
            cause: CoverageCause {
                producer: Some(super::server_id(&rust)),
                root: Some(rust.root.clone()),
                reason: super::current_content_unverified_reason().into(),
                reason_code: None,
            },
        });
        collected.apply_saved_check(&snapshot, &rust, check, Some(&[file]), |_| false);
        let payload = collected.into_payload(&snapshot);
        assert_eq!(
            payload["items"][0]["message"], "live native Rust diagnostic",
            "{payload:#}"
        );
        assert_eq!(
            payload["gaps"][0]["cause"]["producer"], "rust",
            "{payload:#}"
        );
    }

    #[test]
    fn saved_rust_check_does_not_repull_current_typescript_in_a_mixed_project() {
        use crate::lsp::manager::{ensure_file_open_unlocked, start_servers_for_file_unlocked};

        let (_temp, snapshot, rust_file, [rust, _]) = saved_rust_fixture();
        let ts_file = rust.root.join("main.ts");
        let ts_requests = rust.root.join("ts-requests.log");
        std::fs::write(&ts_file, "export const value = 1;\n").unwrap();
        std::fs::write(rust.root.join("tsconfig.json"), "{}").unwrap();
        let ctx = super::super::test_support::DiagnosticsFixture::default();
        {
            let mut lsp = ctx.lsp();
            for kind in [ServerKind::Rust, ServerKind::TypeScript(None)] {
                lsp.override_binary(kind, crate::fake_lsp_test_helper::fake_server_binary());
            }
            lsp.set_extra_env("AFT_FAKE_LSP_PULL", "1");
            lsp.set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "1");
        }
        start_servers_for_file_unlocked(|| ctx.lsp(), &rust_file, &snapshot.config);
        {
            let mut lsp = ctx.lsp();
            lsp.set_extra_env("AFT_FAKE_LSP_PULL", "0");
            lsp.set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "0");
            lsp.set_extra_env(
                "AFT_FAKE_LSP_TYPESCRIPT_SYNC_LOG",
                ts_requests.to_str().unwrap(),
            );
        }
        let opened = ensure_file_open_unlocked(|| ctx.lsp(), &ts_file, &snapshot.config).unwrap();
        let ts = opened
            .server_keys
            .into_iter()
            .find(|key| matches!(key.kind, ServerKind::TypeScript(_)))
            .unwrap();
        let _ = ctx
            .lsp()
            .wait_for_diagnostics_default(&ts_file, std::time::Duration::from_secs(3));
        let saved = std::collections::HashMap::from([(
            rust.clone(),
            super::SavedCheck::fixture(&rust.root),
        )]);
        assert!(saved[&rust].covers(&rust_file));
        assert!(!saved[&rust].covers(&ts_file));
        let (refresh, before) = {
            let lsp = ctx.lsp();
            assert!(lsp.server_supports_pull_for_file(&rust, &ts_file));
            assert!(!lsp.server_supports_pull_for_file(&ts, &ts_file));
            assert!(lsp.has_diagnostic_report_for_server_file(&ts, &ts_file));
            let before = lsp.diagnostic_epoch(&ts, &ts_file).unwrap();
            (
                super::warm_diagnostics_refresh_files(
                    &lsp,
                    &[rust_file.clone(), ts_file.clone()],
                    &saved,
                ),
                before,
            )
        };
        super::sweep_scoped_files(
            &ctx,
            &snapshot.config,
            &rust.root,
            &refresh,
            &[rust.clone(), ts.clone()],
            |key, path| saved.get(key).is_some_and(|check| check.covers(path)),
            Instant::now() + std::time::Duration::from_secs(8),
        );
        assert_eq!(
            ctx.lsp().diagnostic_epoch(&ts, &ts_file),
            Some(before),
            "the warm TypeScript file should not be re-pulled"
        );
        assert!(
            !ts_requests.exists(),
            "unscoped refresh should not send any TypeScript diagnostics requests"
        );
        assert_eq!(refresh, [rust_file]);
    }

    #[test]
    fn scoped_inspect_keeps_restored_compiler_evidence_while_rust_is_indexing() {
        let (payload, probes) = restore_during_rust_startup(false);
        assert_eq!(
            payload["coverage"]["files"], 1,
            "{probes} validation probes; {payload:#}"
        );
        assert_eq!(probes, 2);
        assert!(
            payload["by_producer"]["rust"]["errors"].is_null(),
            "{payload:#}"
        );
        assert_eq!(payload["complete"], false, "{payload:#}");
        assert!(
            payload["notes"]
                .to_string()
                .contains("last completed check"),
            "{payload:#}"
        );
    }

    #[test]
    fn scoped_inspect_revalidates_restored_check_if_rust_input_changes_after_validation() {
        let (payload, probes) = restore_during_rust_startup(true);
        assert_eq!(probes, 3, "{payload:#}");
        assert_eq!(payload["coverage"]["files"], 0, "{payload:#}");
        assert!(
            payload["by_producer"]["rust"]["errors"].is_null(),
            "{payload:#}"
        );
        assert!(
            !payload["notes"]
                .to_string()
                .contains("last completed check"),
            "{payload:#}"
        );
    }

    fn restore_during_rust_startup(edit_after_validation: bool) -> (serde_json::Value, usize) {
        use crate::inspect::diagnostics_host::DiagnosticsHost;
        use crate::inspect::test_support::DiagnosticsFixture;
        use crate::lsp::completed_rust_check::{CompletedRustCheck, Runtime};
        use crate::lsp::manager::{start_servers_for_file_unlocked, LspManager};
        use std::time::Duration;

        struct Host<'a> {
            fixture: DiagnosticsFixture,
            before_forward: &'a dyn Fn(&DiagnosticsFixture),
        }

        impl DiagnosticsHost for Host<'_> {
            fn lsp_manager(&self) -> Arc<parking_lot::Mutex<LspManager>> {
                self.fixture.lsp_manager()
            }

            fn forward_queued_watcher_changes(&self) {
                (self.before_forward)(&self.fixture);
            }
        }

        let (_temp, mut snapshot, file, [rust, _]) = saved_rust_fixture();
        snapshot.config = Arc::new(Config::default());
        let storage = tempfile::tempdir().unwrap();
        let fixture = DiagnosticsFixture::default();
        let binary = crate::fake_lsp_test_helper::fake_server_binary();
        {
            let mut lsp = fixture.lsp();
            lsp.override_binary(ServerKind::Rust, binary.clone());
            lsp.set_extra_env("AFT_FAKE_LSP_SERVER_STATUS", "disabled");
            lsp.set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "1");
        }
        start_servers_for_file_unlocked(|| fixture.lsp(), &file, &snapshot.config);
        assert!(fixture.lsp().server_is_warming(&rust));

        let (entered, probes) = crossbeam_channel::unbounded();
        let (release, proceed) = crossbeam_channel::unbounded();
        let check = CompletedRustCheck::restored_fixture(
            &rust.root,
            storage.path(),
            Runtime {
                binary,
                args: Vec::new(),
                env: Default::default(),
                options: None,
                launch_env: None,
                sandbox: None,
                validation_gate: Some((entered, proceed)),
            },
        );
        fixture
            .lsp()
            .install_completed_rust_check_for_test(&rust, check);

        // Let both initial validations finish: the one that skips waiting for
        // Rust to settle, and the one that skips opening covered files.
        release.send(()).unwrap();
        release.send(()).unwrap();
        // Without an edit, hold any later probe past the reply deadline. With
        // an edit, let the new fingerprint prove that the saved record is stale.
        if edit_after_validation {
            release.send(()).unwrap();
        }
        let saved = LspManager::saved_rust_checks_unlocked(
            &fixture.lsp_manager(),
            Instant::now() + Duration::from_secs(10),
        );
        assert!(saved[&rust].covers(&file));
        let forwards = std::cell::Cell::new(0);
        let edited = std::cell::Cell::new(false);
        let ctx = Host {
            fixture,
            before_forward: &|fixture| {
                forwards.set(forwards.get() + 1);
                // The second flush is after validation skipped the file sweep.
                if edit_after_validation && forwards.get() == 2 {
                    let text = "pub fn answer() -> u8 { missing }\n";
                    std::fs::write(&file, text).unwrap();
                    let mut lsp = fixture.lsp();
                    let before = lsp.warming_rust_check_input_stamp(&rust).unwrap();
                    lsp.notify_file_changed_if_running(&file, text, &snapshot.config)
                        .unwrap();
                    assert_ne!(lsp.warming_rust_check_input_stamp(&rust), Some(before));
                    edited.set(true);
                }
            },
        };
        let super::JobOutcome::Fresh { payload } = super::run_diagnostics_category(
            &ctx,
            &snapshot,
            &JobScope::for_project(&rust.root),
            true,
            None,
            false,
            &[],
            &[],
            std::slice::from_ref(&rust),
            &[],
            Some(Instant::now() + Duration::from_secs(10)),
            Vec::new(),
            false,
        ) else {
            panic!("scoped diagnostics must return a payload")
        };
        drop(release);
        assert_eq!(edited.get(), edit_after_validation);
        (payload, probes.try_iter().count())
    }

    #[test]
    fn ready_rust_analyzer_still_answers_native_pull_when_saved_compiler_check_covers_file() {
        let (_temp, snapshot, file, [rust, _]) = saved_rust_fixture();
        let ctx = super::super::test_support::DiagnosticsFixture::default();
        {
            let mut lsp = ctx.lsp();
            lsp.override_binary(
                ServerKind::Rust,
                crate::fake_lsp_test_helper::fake_server_binary(),
            );
            lsp.set_extra_env("AFT_FAKE_LSP_PULL", "1");
            lsp.set_extra_env("AFT_FAKE_LSP_DISABLE_PUSH", "1");
        }
        let deadline = Instant::now() + std::time::Duration::from_secs(8);
        crate::lsp::manager::start_servers_for_file_unlocked(|| ctx.lsp(), &file, &snapshot.config);
        loop {
            let mut lsp = ctx.lsp();
            lsp.drain_events();
            if lsp.has_client(&rust) && !lsp.server_is_warming(&rust) {
                assert!(lsp.server_supports_pull_for_file(&rust, &file));
                assert!(!lsp.has_current_native_rust_report(&rust, &file));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the fake Rust analyzer did not become ready"
            );
            drop(lsp);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let check = crate::lsp::completed_rust_check::SavedCheck::fixture(&rust.root);
        let sweep = super::sweep_scoped_files(
            &ctx,
            &snapshot.config,
            &rust.root,
            std::slice::from_ref(&file),
            std::slice::from_ref(&rust),
            |_, file| check.covers(file),
            deadline,
        );
        assert!(sweep.unanswered.is_empty(), "{:?}", sweep.unanswered);
        assert!(ctx.lsp().has_current_native_rust_report(&rust, &file));
    }

    #[test]
    fn diagnostic_authority_saved_rust_check_does_not_cover_an_unanswered_custom_producer() {
        let (_temp, snapshot, file, [rust, custom]) = saved_rust_fixture();
        let ctx = super::super::test_support::DiagnosticsFixture::default();
        let files = [file];
        assert!(super::inspect_producer_keys_for_file(&snapshot, &files[0]).contains(&custom));
        let check = crate::lsp::completed_rust_check::SavedCheck::fixture(&rust.root);
        assert!(check.covers(&files[0]));
        let mut collected = DiagnosticsCollection::default();
        collected.apply_saved_check(&snapshot, &rust, check, Some(&files), |_| false);
        collected.record_scope_coverage_gaps(&ctx, &snapshot, &files, None, None);
        let payload = collected.into_payload(&snapshot);
        assert_eq!(payload["complete"], false, "{payload:#}");
        assert!(
            payload["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|gap| gap["cause"]["producer"] == "custom-lint"),
            "{payload:#}"
        );
    }

    #[test]
    fn empty_applicability_is_vacuously_complete() {
        let collection = DiagnosticsCollection {
            applicability_is_empty: true,
            ..DiagnosticsCollection::default()
        };

        assert!(collection.is_complete());
    }

    #[test]
    fn incomplete_collection_cannot_be_promoted_to_a_payload() {
        let mut collection = collection();
        collection
            .servers_pending
            .insert(("rust-analyzer".into(), PathBuf::from("/repo")));
        assert!(!collection.is_complete());
    }

    #[test]
    fn provisional_collection_cannot_be_promoted_to_a_payload() {
        let mut collection = collection();
        collection.diagnostics[0].provisional = true;
        assert!(!collection.is_complete());
    }

    #[test]
    fn started_producers_without_authoritative_reports_are_named_gaps() {
        let ctx = crate::inspect::test_support::DiagnosticsFixture::default();
        let expected = [ServerKind::Rust].map(|kind| ServerKey {
            kind,
            root: PathBuf::from("/repo"),
        });
        let collection =
            super::collect_warm_working_set(&ctx, &snapshot(), &expected, None, None, None, &[]);
        assert!(!collection.is_complete());
        let payload = collection.into_payload(&snapshot());
        assert!(payload["errors"].is_null(), "{payload:#}");
        let gaps = payload["gaps"].as_array().expect("named gaps");
        assert_eq!(gaps.len(), 1, "{payload:#}");
        assert!(gaps
            .iter()
            .any(|gap| gap["producer"] == "rust" && gap["kind"] == "checking_producer"));
        for producer in ["rust"] {
            assert!(payload["by_producer"]
                .as_object()
                .unwrap()
                .contains_key(producer));
            assert!(payload["by_producer"][producer]["errors"].is_null());
        }
    }

    #[test]
    fn external_reports_are_collected_only_for_the_requested_files() {
        let ctx = crate::inspect::test_support::DiagnosticsFixture::default();
        let external = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(external.path());
        let outside = root.join("selected.rs");
        let unrelated = root.join("unrelated.rs");
        let key = ServerKey {
            kind: ServerKind::Rust,
            root: root.clone(),
        };
        for file in [&outside, &unrelated] {
            std::fs::write(file, "pub fn f() {}\n").unwrap();
            let mut diagnostic = collection().diagnostics.remove(0).diagnostic;
            diagnostic.file = file.clone();
            ctx.lsp().diagnostics_store_mut_for_test().publish(
                key.clone(),
                file.clone(),
                vec![diagnostic],
            );
            ctx.lsp().certify_diagnostic_content_for_test(file);
        }
        let files = [outside.clone()];
        let mut approved = snapshot();
        approved.approved_project_folders.push(root);
        let scoped =
            super::collect_warm_working_set(&ctx, &approved, &[], None, Some(&files), None, &[]);
        assert_eq!(scoped.diagnostics.len(), 1);
        assert_eq!(scoped.diagnostics[0].diagnostic.file, outside);
        assert_eq!(scoped.producer_reports.len(), 1);
        assert_eq!(scoped.producer_reports[0].1, outside);

        let unscoped = super::collect_warm_working_set(&ctx, &approved, &[], None, None, None, &[]);
        assert!(unscoped.diagnostics.is_empty());
        assert!(unscoped.producer_reports.is_empty());

        approved.approved_project_folders.clear();
        let revoked =
            super::collect_warm_working_set(&ctx, &approved, &[], None, Some(&files), None, &[]);
        assert!(revoked.diagnostics.is_empty());
        assert!(revoked.producer_reports.is_empty());
    }

    #[test]
    fn scoped_batch_does_not_certify_an_unanswered_file_from_another_producers_report() {
        let ctx = crate::inspect::test_support::DiagnosticsFixture::default();
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("selected.rs");
        std::fs::write(&file, "pub fn f() {}\n").unwrap();
        // The store is keyed by the normalized path used at LSP ingestion.
        // The lookup can still use the verbatim spelling Windows returns.
        let lookup = std::fs::canonicalize(&file).unwrap();
        let file = crate::path_identity::normalize_path(&lookup);
        let root = file.parent().unwrap().to_path_buf();
        let producer = ServerKey {
            kind: ServerKind::Rust,
            root: root.clone(),
        };
        ctx.lsp().diagnostics_store_mut_for_test().publish(
            producer.clone(),
            file.clone(),
            Vec::new(),
        );
        ctx.lsp().certify_diagnostic_content_for_test(&file);
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft-inspect"),
            Arc::default(),
            Default::default(),
        );
        assert_eq!(
            super::scoped_file_coverage(&ctx, &snapshot, &lookup, None, false),
            super::ScopedFileCoverage::Covered
        );
        assert_eq!(
            super::scoped_file_coverage(
                &ctx,
                &snapshot,
                &lookup,
                Some(&HashSet::from([producer])),
                false
            ),
            super::ScopedFileCoverage::Covered
        );
        let batch = HashSet::from([ServerKey {
            kind: ServerKind::Custom(Arc::from("custom-lint")),
            root,
        }]);
        assert_eq!(
            super::scoped_file_coverage(&ctx, &snapshot, &lookup, Some(&batch), false),
            super::ScopedFileCoverage::NoReport
        );
    }

    #[cfg(unix)]
    #[test]
    fn external_reports_match_symlinked_scope_without_rewriting_paths() {
        let ctx = crate::inspect::test_support::DiagnosticsFixture::default();
        let external = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(external.path());
        let real = root.join("real");
        let alias = root.join("alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let file = real.join("selected.rs");
        std::fs::write(&file, "pub fn f() {}\n").unwrap();
        let mut diagnostic = collection().diagnostics.remove(0).diagnostic;
        diagnostic.file = file.clone();
        let key = ServerKey {
            kind: ServerKind::Rust,
            root: real.clone(),
        };
        ctx.lsp()
            .diagnostics_store_mut_for_test()
            .publish(key, file.clone(), vec![diagnostic]);
        ctx.lsp().certify_diagnostic_content_for_test(&file);

        let files = [alias.join("selected.rs")];
        assert_ne!(files[0], file);
        let mut approved = snapshot();
        approved.approved_project_folders.push(real);
        let scoped =
            super::collect_warm_working_set(&ctx, &approved, &[], None, Some(&files), None, &[]);
        assert_eq!(scoped.diagnostics.len(), 1);
        assert_eq!(scoped.diagnostics[0].diagnostic.file, file);
        assert_eq!(scoped.producer_reports[0].1, file);
    }

    fn typescript_sync_exclusion_fixture() -> (
        tempfile::TempDir,
        crate::inspect::test_support::DiagnosticsFixture,
        InspectSnapshot,
        PathBuf,
        PathBuf,
        crate::inspect::scoped_diagnostics_sweep::ScopedSweep,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let configured = root.join("configured");
        let external = root.join("external");
        std::fs::create_dir(&configured).unwrap();
        std::fs::create_dir(&external).unwrap();
        std::fs::write(
            external.join("tsconfig.json"),
            r#"{"include":["included.ts"]}"#,
        )
        .unwrap();
        let included = external.join("included.ts");
        let excluded = external.join("excluded.ts");
        let mut sweep = crate::inspect::scoped_diagnostics_sweep::ScopedSweep::default();
        for file in [&included, &excluded] {
            std::fs::write(file, "export const broken: number = \"wrong\";\n").unwrap();
            let mut diagnostic = collection().diagnostics.remove(0).diagnostic;
            diagnostic.file = file.clone();
            sweep.requested_reports.insert(
                (
                    file.clone(),
                    ServerKey {
                        kind: ServerKind::TypeScript(None),
                        root: external.clone(),
                    },
                ),
                Ok(vec![diagnostic]),
            );
        }
        let ctx = crate::inspect::test_support::DiagnosticsFixture::default();
        let snapshot = InspectSnapshot::new(
            configured.clone(),
            configured.join(".aft"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        (temp, ctx, snapshot, included, excluded, sweep)
    }

    #[test]
    fn typescript_sync_excluded_external_report_keeps_exclusion_gap() {
        let (_temp, ctx, snapshot, included, excluded, mut sweep) =
            typescript_sync_exclusion_fixture();
        sweep
            .requested_reports
            .retain(|(file, _), _| file != &included);
        let files = [excluded.clone()];
        let mut collected = super::collect_warm_working_set(
            &ctx,
            &snapshot,
            &[],
            None,
            Some(&files),
            Some(&sweep),
            &[],
        );
        collected.record_scope_coverage_gaps(&ctx, &snapshot, &files, Some(&sweep), None);
        assert_eq!(collected.scope_coverage_gaps.len(), 1);
        assert_eq!(collected.scope_coverage_gaps[0].file, excluded);
        assert_eq!(
            collected.scope_coverage_gaps[0].reason,
            "the file is excluded from diagnostics by its tsconfig"
        );
        assert!(collected.diagnostics.is_empty());
        assert!(collected.producer_reports.is_empty());
    }

    #[test]
    fn typescript_sync_membership_keeps_producer_counts_equal_to_diagnostic_totals() {
        let (_temp, ctx, snapshot, included, excluded, sweep) = typescript_sync_exclusion_fixture();
        let files = [included, excluded];
        let collected = super::collect_warm_working_set(
            &ctx,
            &snapshot,
            &[],
            None,
            Some(&files),
            Some(&sweep),
            &[],
        );
        assert_eq!(collected.diagnostics.len(), 1);
        assert_eq!(
            collected
                .producer_reports
                .iter()
                .map(|(_, _, rows)| rows.len())
                .sum::<usize>(),
            collected.diagnostics.len()
        );
        let payload = collected.into_payload(&snapshot);
        assert_eq!(payload["errors"], 1, "{payload:#}");
        assert_eq!(
            payload["by_producer"]["typescript"]["errors"], payload["errors"],
            "{payload:#}"
        );
        assert_eq!(payload["items"].as_array().unwrap().len(), 1, "{payload:#}");
    }

    #[test]
    fn warm_jsconfig_exclusion_suppresses_only_typescript_reports() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        std::fs::write(root.join("jsconfig.json"), r#"{"include":["src"]}"#).unwrap();
        let file = root.join("other.mjs");
        std::fs::write(&file, "debugger;\n").unwrap();
        let ctx = crate::inspect::test_support::DiagnosticsFixture::default();
        for (kind, message) in [
            (ServerKind::TypeScript(None), "TypeScript finding"),
            (
                ServerKind::TypeScriptNative(Arc::from("7")),
                "native TypeScript finding",
            ),
            (ServerKind::Biome, "Biome finding"),
        ] {
            let key = ServerKey {
                kind,
                root: root.clone(),
            };
            let mut diagnostic = collection().diagnostics.remove(0).diagnostic;
            diagnostic.file = file.clone();
            diagnostic.message = message.into();
            ctx.lsp()
                .diagnostics_store_mut_for_test()
                .publish(key, file.clone(), vec![diagnostic]);
        }
        ctx.lsp().certify_diagnostic_content_for_test(&file);
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft"),
            Arc::default(),
            Default::default(),
        );
        let payload = super::collect_warm_working_set(&ctx, &snapshot, &[], None, None, None, &[])
            .into_payload(&snapshot);
        assert_eq!(payload["errors"], 1, "{payload:#}");
        assert_eq!(
            payload["items"][0]["message"], "Biome finding",
            "{payload:#}"
        );
        assert_eq!(payload["by_producer"]["biome"]["errors"], 1, "{payload:#}");
        assert!(
            payload["by_producer"]["typescript"].is_null(),
            "{payload:#}"
        );
        assert!(
            payload["by_producer"]["typescript-native"].is_null(),
            "{payload:#}"
        );
    }

    #[test]
    fn scoped_request_reports_share_authority_for_typescript_and_python() {
        let (_temp, ctx, snapshot, included, excluded, mut sweep) =
            typescript_sync_exclusion_fixture();
        let python = snapshot.project_root.join("broken.py");
        std::fs::write(&python, "value: int = 'wrong'\n").unwrap();
        let key = ServerKey {
            kind: ServerKind::Python,
            root: snapshot.project_root.clone(),
        };
        let mut diagnostic = collection().diagnostics.remove(0).diagnostic;
        diagnostic.file = python.clone();
        ctx.lsp()
            .diagnostics_store_mut_for_test()
            .publish(key.clone(), python.clone(), Vec::new());
        sweep
            .requested_reports
            .insert((python.clone(), key.clone()), Ok(vec![diagnostic]));
        let files = [included.clone(), excluded.clone(), python.clone()];
        let mut collected = super::collect_warm_working_set(
            &ctx,
            &snapshot,
            &[],
            None,
            Some(&files),
            Some(&sweep),
            &[],
        );
        collected.record_scope_coverage_gaps(&ctx, &snapshot, &files, Some(&sweep), None);
        assert_eq!(collected.diagnostics.len(), 2);
        assert_eq!(collected.producer_reports.len(), 2);
        assert!(collected
            .producer_reports
            .iter()
            .all(|(_, file, _)| file != &excluded));
        assert_eq!(collected.scope_coverage_gaps.len(), 1);
        assert_eq!(collected.scope_coverage_gaps[0].file, excluded);

        // A failed new pull cannot borrow the old clean push, even while the
        // TypeScript answer for another file is successful.
        sweep
            .requested_reports
            .insert((python.clone(), key), Err("python pull timed out".into()));
        let files = [included, python.clone()];
        let mut collected = super::collect_warm_working_set(
            &ctx,
            &snapshot,
            &[],
            None,
            Some(&files),
            Some(&sweep),
            &[],
        );
        collected.record_scope_coverage_gaps(&ctx, &snapshot, &files, Some(&sweep), None);
        assert_eq!(collected.producer_reports.len(), 1);
        assert_eq!(collected.scope_coverage_gaps.len(), 1);
        assert_eq!(collected.scope_coverage_gaps[0].file, python);
        assert_eq!(
            collected.scope_coverage_gaps[0].cause.producer.as_deref(),
            Some("python")
        );
        assert_eq!(
            collected.scope_coverage_gaps[0].cause.reason,
            "python pull timed out"
        );
    }

    #[test]
    fn settled_producers_drop_leftover_provisional_rows_instead_of_refusing() {
        let mut collection = collection();
        collection.producers_settled = true;
        collection.diagnostics[0].provisional = true;
        assert!(collection.is_reportable());
        let payload = collection.into_payload(&snapshot());
        assert_eq!(payload["errors"], 0);
        assert!(payload["items"].as_array().is_some_and(Vec::is_empty));
    }

    #[test]
    fn fresh_payload_contains_only_authoritative_counts_and_items() {
        let payload = collection().into_payload(&snapshot());
        assert_eq!(payload["errors"], 1);
        assert_eq!(payload["warnings"], 0);
        assert!(payload.get("server_ran").is_none());
        assert!(payload.get("complete").is_none());
        assert!(payload.get("status").is_none());
        assert!(payload.get("provisional_counts").is_none());
    }

    #[test]
    fn terminal_producer_failure_is_a_reportable_named_gap() {
        let mut collection = collection();
        collection
            .producer_failures
            .insert("astro".into(), "initialize failed".into());

        assert!(collection.is_reportable());
        assert!(!collection.is_complete());
        let payload = collection.into_payload(&snapshot());
        assert_eq!(payload["complete"], false);
        assert_eq!(payload["gaps"][0]["kind"], "failed_producer");
        assert_eq!(payload["gaps"][0]["producer"], "astro");
        assert_eq!(payload["gaps"][0]["reason"], "initialize failed");
    }

    /// Each failed server is its own gap row naming its workspace root, so
    /// two failed rust-analyzer workspaces are told apart.
    #[test]
    fn producer_failure_gaps_name_their_server_root() {
        let mut collection = collection();
        for (root, reason) in [
            ("/repo", "still indexing"),
            ("/repo/spikes/x", "Failed to load workspaces."),
        ] {
            let key = ServerKey {
                kind: ServerKind::Rust,
                root: PathBuf::from(root),
            };
            collection
                .producer_failures
                .insert("rust".into(), reason.into());
            collection
                .producer_failures_by_key
                .insert(key, reason.into());
        }
        let payload = collection.into_payload(&snapshot());
        let gaps = payload["gaps"].as_array().expect("gaps");
        assert_eq!(gaps.len(), 2, "{payload:#}");
        assert_eq!(gaps[0]["root"], ".");
        assert_eq!(gaps[0]["reason"], "still indexing");
        assert_eq!(gaps[1]["root"], "spikes/x");
        assert_eq!(gaps[1]["reason"], "Failed to load workspaces.");
    }

    #[test]
    fn scope_filter_keeps_only_in_scope_authoritative_findings() {
        let mut collection = collection();
        collection.diagnostics.push(CollectedDiagnostic {
            diagnostic: StoredDiagnostic {
                file: PathBuf::from("/repo/other/outside.rs"),
                line: 1,
                column: 1,
                end_line: 1,
                end_column: 2,
                severity: DiagnosticSeverity::Error,
                message: "outside scope".into(),
                code: None,
                source: None,
            },
            provisional: false,
            producer: None,
        });
        collection.diagnostics.push(CollectedDiagnostic {
            diagnostic: StoredDiagnostic {
                file: PathBuf::from("/repo/src/main.rs"),
                line: 9,
                column: 1,
                end_line: 9,
                end_column: 2,
                severity: DiagnosticSeverity::Warning,
                message: "warming lead".into(),
                code: None,
                source: None,
            },
            provisional: true,
            producer: None,
        });

        let scope = JobScope::from_roots(
            PathBuf::from("/repo"),
            vec![PathBuf::from("/repo/src/main.rs")],
        );
        collection.apply_scope(&scope);

        assert_eq!(
            collection.diagnostics.len(),
            1,
            "scope must drop out-of-scope rows and warming rows"
        );
        assert_eq!(
            collection.diagnostics[0].diagnostic.file,
            PathBuf::from("/repo/src/main.rs")
        );
        assert!(!collection.diagnostics[0].provisional);
    }

    #[test]
    fn scope_coverage_gap_renders_a_named_incomplete_file() {
        let mut collection = collection();
        collection.scope_coverage_gaps.push(ScopedCoverageGap {
            file: PathBuf::from("/repo/src/lib.rs"),
            reason: "no LSP producer has a current diagnostic report for this file",
            cause: CoverageCause {
                producer: Some("rust".into()),
                root: Some(PathBuf::from("/repo")),
                reason: "rust-analyzer is unavailable".into(),
                reason_code: None,
            },
        });

        let payload = collection.into_payload(&snapshot());
        assert_eq!(payload["complete"], false);
        let gap = payload["gaps"]
            .as_array()
            .and_then(|gaps| gaps.iter().find(|gap| gap["kind"] == "uncovered_file"))
            .expect("uncovered_file gap");
        assert_eq!(gap["file"], "src/lib.rs");
        assert_eq!(
            gap["reason"],
            "no LSP producer has a current diagnostic report for this file"
        );
        // The cause names the producer and its root so inspect can group
        // files that are missing diagnostics for the same reason.
        assert_eq!(
            gap["cause"],
            serde_json::json!({
                "producer": "rust",
                "root": ".",
                "reason": "rust-analyzer is unavailable",
            })
        );
    }

    fn binary_missing(kind: ServerKind, root: &Path) -> ApplicableServerFailure {
        ApplicableServerFailure {
            server_key: ServerKey {
                kind,
                root: root.to_path_buf(),
            },
            result: ServerAttemptResult::BinaryNotInstalled {
                binary: "typescript-language-server".into(),
            },
        }
    }

    #[test]
    fn missing_node_modules_names_the_install_remedy() {
        let temp = tempfile::tempdir().expect("tempdir");
        let project = temp.path();
        let web = project.join("web");
        std::fs::create_dir_all(&web).expect("web dir");
        std::fs::write(web.join("package.json"), "{}\n").expect("package.json");

        let mut collection = DiagnosticsCollection::default();
        collection.record_producer_failures(
            &[binary_missing(ServerKind::TypeScript(None), &web)],
            project,
        );
        assert_eq!(
            collection.producer_failures["typescript"],
            "typescript-language-server is unavailable; no node_modules in web: the project's \
             dependencies are not installed; run your package manager's install"
        );
    }

    #[test]
    fn inspect_noise_missing_docker_server_names_files_and_next_step() {
        let temp = tempfile::tempdir().expect("tempdir");
        let project = crate::path_identity::canonicalize_normalized(temp.path());
        std::fs::create_dir_all(project.join("images")).unwrap();
        std::fs::write(project.join("Dockerfile"), "FROM scratch\n").unwrap();
        // Plain Dockerfile is a root marker, not a registered extension. Keep
        // the affected list aligned with the existing producer routing.
        std::fs::write(project.join("images/base.dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(project.join("images/app.dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(project.join("images/ignored.dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(project.join(".aftignore"), "images/ignored.dockerfile\n").unwrap();
        let snapshot = InspectSnapshot::new(
            project.clone(),
            project.join(".aft"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        let ctx = crate::inspect::test_support::DiagnosticsFixture::default();
        let failure = ApplicableServerFailure {
            server_key: ServerKey {
                kind: ServerKind::Dockerfile,
                root: project.clone(),
            },
            result: ServerAttemptResult::BinaryNotInstalled {
                binary: "docker-langserver".into(),
            },
        };
        let run = |scope: &JobScope, scoped| {
            let super::JobOutcome::Fresh { payload } = super::run_diagnostics_category(
                &ctx,
                &snapshot,
                scope,
                scoped,
                None,
                false,
                std::slice::from_ref(&failure),
                &[],
                &[],
                &[],
                None,
                Vec::new(),
                false,
            ) else {
                panic!("missing producer must return a named gap")
            };
            payload
        };
        let payload = run(&JobScope::for_project(&project), false);
        assert_eq!(payload["complete"], false);
        assert_eq!(payload["errors"], serde_json::Value::Null);
        let gap = &payload["gaps"][0];
        assert_eq!(
            gap["affected_files"],
            serde_json::json!(["images/app.dockerfile", "images/base.dockerfile"])
        );
        let reason = gap["reason"].as_str().unwrap();
        assert_eq!(reason, "docker-language-server or docker-langserver is unavailable. Dockerfile diagnostics are unavailable. Ask the person to set up the Dockerfile language server.");
        let scope = JobScope::from_roots(&project, vec![project.join("images/app.dockerfile")]);
        let scoped = run(&scope, true);
        assert_eq!(scoped["complete"], false);
        assert_eq!(scoped["scope_files"], 1);
        assert!(
            scoped.get("coverage").is_none(),
            "warm collection must not claim a sweep"
        );
        // Scoped requests already name their uncovered paths: no second list.
        assert!(scoped["gaps"][0].get("affected_files").is_none());
        assert_eq!(scoped["gaps"].as_array().unwrap().len(), 2);
        assert_eq!(scoped["gaps"][1]["file"], "images/app.dockerfile");
    }

    #[test]
    fn installed_dependencies_or_non_node_servers_get_no_install_remedy() {
        let temp = tempfile::tempdir().expect("tempdir");
        let project = temp.path();
        let web = project.join("web");
        std::fs::create_dir_all(&web).expect("web dir");
        std::fs::write(web.join("package.json"), "{}\n").expect("package.json");

        // A Rust root that happens to hold a package.json: installing Node
        // dependencies would not provide rust-analyzer.
        assert_eq!(
            missing_dependency_hint(&binary_missing(ServerKind::Rust, &web), project),
            None
        );
        // Dependencies installed at the project root, which the binary
        // resolver also searches: the binary is missing for another reason.
        std::fs::create_dir_all(project.join("node_modules")).expect("node_modules");
        assert_eq!(
            missing_dependency_hint(&binary_missing(ServerKind::TypeScript(None), &web), project),
            None
        );
    }
}

#[cfg(test)]
mod environmental_count_tests {
    use std::path::PathBuf;

    use super::{severity_counts, CollectedDiagnostic};
    use crate::lsp::diagnostics::{DiagnosticSeverity, StoredDiagnostic};

    fn diag(line: u32, message: &str) -> StoredDiagnostic {
        StoredDiagnostic {
            file: PathBuf::from("/repo/src/mixed.ts"),
            line,
            column: 1,
            end_line: line,
            end_column: 2,
            severity: DiagnosticSeverity::Error,
            message: message.into(),
            code: None,
            source: None,
        }
    }

    #[test]
    fn severity_counts_exclude_environmental_on_same_file() {
        let diagnostics = vec![
            CollectedDiagnostic {
                diagnostic: diag(1, "Cannot find name 'x'."),
                provisional: false,
                producer: None,
            },
            CollectedDiagnostic {
                diagnostic: diag(
                    2,
                    "Failed to load schema from https://example.com/schema.json",
                ),
                provisional: false,
                producer: None,
            },
        ];
        let (errors, warnings, _, _) = severity_counts(&diagnostics);
        assert_eq!(
            errors, 1,
            "inspect summary must count only non-environmental errors"
        );
        assert_eq!(warnings, 0);
    }
}

#[cfg(test)]
mod environmental_render_tests {
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};

    use super::diagnostic_item;
    use crate::config::Config;
    use crate::inspect::job::InspectSnapshot;
    use crate::lsp::diagnostics::{DiagnosticSeverity, StoredDiagnostic};
    use crate::parser::SymbolCache;

    fn snapshot() -> InspectSnapshot {
        InspectSnapshot::new(
            PathBuf::from("/repo"),
            PathBuf::from("/repo/.aft"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        )
    }

    fn stored(message: &str) -> StoredDiagnostic {
        StoredDiagnostic {
            file: PathBuf::from("/repo/package.json"),
            line: 2,
            column: 5,
            end_line: 2,
            end_column: 6,
            severity: DiagnosticSeverity::Error,
            message: message.into(),
            code: None,
            source: Some("json".into()),
        }
    }

    #[test]
    fn detail_row_tags_environmental_message() {
        let item = diagnostic_item(
            &snapshot(),
            &super::CollectedDiagnostic {
                diagnostic: stored("Failed to load schema from https://example.com/schema.json"),
                provisional: false,
                producer: None,
            },
        );
        assert_eq!(
            item["message"].as_str(),
            Some("Failed to load schema from https://example.com/schema.json [environmental]")
        );
    }

    #[test]
    fn detail_row_leaves_real_errors_untagged() {
        let item = diagnostic_item(
            &snapshot(),
            &super::CollectedDiagnostic {
                diagnostic: stored("Cannot find name 'typo'."),
                provisional: false,
                producer: None,
            },
        );
        assert_eq!(item["message"].as_str(), Some("Cannot find name 'typo'."));
    }

    #[test]
    fn detail_row_tags_warming_diagnostics() {
        let item = diagnostic_item(
            &snapshot(),
            &super::CollectedDiagnostic {
                diagnostic: stored("temporary analyzer result"),
                provisional: true,
                producer: None,
            },
        );
        assert_eq!(
            item["message"].as_str(),
            Some("temporary analyzer result (analyzer warming)")
        );
    }
}

/// The tier-2 diagnostics scan enumerates its own candidate files; they must
/// follow the same ignore rules as the rest of AFT in a plain folder.
#[cfg(test)]
mod ignore_rule_candidate_tests {
    use std::path::Path;
    use std::sync::{Arc, RwLock};

    use super::{scoped_coverage_candidates, DiagnosticsCollection};
    use crate::config::Config;
    use crate::data_layer::ignore_rules::ignore_rules_fixture as fixture;
    use crate::inspect::job::{InspectSnapshot, JobScope};
    use crate::parser::SymbolCache;

    fn candidates(root: &Path) -> std::collections::BTreeSet<String> {
        let root = crate::path_identity::canonicalize_normalized(root);
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft-inspect"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        let files = scoped_coverage_candidates(
            &snapshot,
            &JobScope::for_project(root.clone()),
            &snapshot.config,
            None,
            false,
        );
        assert!(files.walk_complete);
        fixture::relative_set(&root, &files.files)
    }

    #[test]
    fn diagnostics_candidates_honour_gitignore_in_non_git_root_like_git_root() {
        let plain = tempfile::tempdir().unwrap();
        let git = tempfile::tempdir().unwrap();
        fixture::write(plain.path(), false);
        fixture::write(git.path(), true);

        let plain_files = candidates(plain.path());
        fixture::assert_honours_ignore_rules(&plain_files, "non-git diagnostics candidates");
        assert_eq!(plain_files, candidates(git.path()));
    }

    #[test]
    fn scoped_candidate_entry_limit_reports_incomplete_walk() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        for index in 0..10 {
            std::fs::write(root.join(format!("unsupported-{index}.txt")), "text").unwrap();
        }
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft-inspect"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        let scope = JobScope::for_project(root);
        let files = super::scoped_coverage_candidates_with_budget(
            &snapshot,
            &scope,
            &snapshot.config,
            super::ScopeWalkBudget::with_entry_limit(None, 4),
            false,
            false,
        );
        assert!(files.files.is_empty());
        let ctx = crate::inspect::test_support::DiagnosticsFixture::default();
        let outcome = super::run_diagnostics_category(
            &ctx,
            &snapshot,
            &scope,
            true,
            Some(&files),
            true,
            &[],
            &[],
            &[],
            &[],
            None,
            Vec::new(),
            false,
        );
        let crate::inspect::job::JobOutcome::Fresh { payload } = outcome else {
            panic!("expected diagnostics payload");
        };
        assert_eq!(payload["complete"], false, "{payload:#}");
        assert!(
            payload["gaps"].as_array().unwrap().iter().any(|gap| {
                gap["kind"] == "analysis_incomplete" && gap["producer"] == "scoped file walk"
            }),
            "{payload:#}"
        );
    }

    #[test]
    fn unscoped_failure_file_walk_obeys_inspect_deadline_and_keeps_gap() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        std::fs::write(root.join("main.ts"), "export const main = 1;").unwrap();
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft-inspect"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        let mut collection = DiagnosticsCollection::default();
        collection.record_unscoped_failure_files(
            &snapshot,
            &JobScope::for_project(root),
            Some(std::time::Instant::now()),
            false,
        );
        assert!(collection.scope_walk_truncated);
        assert!(collection.producer_failure_files.is_empty());
    }

    #[test]
    fn scoped_candidate_deadline_retains_incomplete_inventory() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        std::fs::write(root.join("main.ts"), "export const main = 1;").unwrap();
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft-inspect"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        );
        let files = scoped_coverage_candidates(
            &snapshot,
            &JobScope::for_project(root),
            &snapshot.config,
            Some(std::time::Instant::now()),
            false,
        );
        assert!(files.files.is_empty());
        assert!(!files.walk_complete);
    }

    #[test]
    fn scoped_candidates_share_applicability_inside_and_outside_project_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        let other = tempfile::tempdir().unwrap();
        let other_root = crate::path_identity::canonicalize_normalized(other.path());
        for (name, content) in [
            ("package.json", "{}"),
            ("tsconfig.json", "{\"include\":[\"*.ts\"]}"),
            ("first.ts", "export const first = 1;"),
            ("second.ts", "export const second = 2;"),
        ] {
            std::fs::write(root.join(name), content).unwrap();
        }
        let selected_files = |project_root: &Path| {
            let snapshot = InspectSnapshot::new(
                project_root.to_path_buf(),
                project_root.join(".aft-inspect"),
                Arc::new(Config::default()),
                Arc::new(RwLock::new(SymbolCache::new())),
            );
            let candidates = scoped_coverage_candidates(
                &snapshot,
                &JobScope::from_roots(project_root.to_path_buf(), vec![root.clone()]),
                &snapshot.config,
                None,
                false,
            );
            assert!(candidates.walk_complete);
            fixture::relative_set(&root, &candidates.files)
        };
        let typescript_only = ["first.ts".to_string(), "second.ts".to_string()].into();
        assert_eq!(selected_files(&root), typescript_only);
        assert_eq!(selected_files(&other_root), typescript_only);
        std::fs::write(root.join("biome.json"), "{}").unwrap();
        let with_json = [
            "first.ts",
            "second.ts",
            "package.json",
            "tsconfig.json",
            "biome.json",
        ]
        .map(str::to_string)
        .into();
        assert_eq!(selected_files(&root), with_json);
        assert_eq!(selected_files(&other_root), with_json);
    }

    #[test]
    fn scoped_candidates_skip_nested_server_fixture_workspaces() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("main.ts"), "export const main = 1;").unwrap();
        for directory in ["fixtures", "testdata", "spikes"] {
            let nested = temp.path().join(directory).join("workspace");
            std::fs::create_dir_all(&nested).unwrap();
            std::fs::write(nested.join("package.json"), "{}").unwrap();
            std::fs::write(nested.join("nested.ts"), "export const nested = 1;").unwrap();
        }
        assert_eq!(candidates(temp.path()), ["main.ts".to_string()].into());
        assert_eq!(
            candidates(&temp.path().join("fixtures/workspace")),
            ["nested.ts".to_string()].into(),
        );
    }
}
