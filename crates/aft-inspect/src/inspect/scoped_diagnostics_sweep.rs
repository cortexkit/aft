//! Make the language servers of a scoped inspect analyze the scoped files.
//!
//! Servers publish diagnostics only for files they have been told about:
//! TypeScript and rust-analyzer analyze a file once it is opened
//! (`textDocument/didOpen`), and rust-analyzer's `cargo check` results reach
//! the client only when a check run finishes. Reading only what servers have
//! already published therefore leaves most scoped files unknown even when
//! every server works. A blocking scoped inspect runs this sweep first: it
//! asks servers that support pull diagnostics for each scoped file, opens the
//! remaining files in servers that only push, waits within the inspect budget
//! for their reports and for a running `cargo check` to finish, and closes
//! the documents it opened once the diagnostics have been read.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::diagnostics_host::DiagnosticsHost;
use crate::config::Config;
use crate::lsp::client::RustCheckState;
use crate::lsp::diagnostics::StoredDiagnostic;
use crate::lsp::manager::checker_crash_restart::{
    start_replacement_unlocked, RESTARTED_WHILE_PULLING_REASON,
};
use crate::lsp::manager::{LspManager, PullFileOutcome, START_IN_PROGRESS_REASON};
use crate::lsp::registry::{servers_for_file, ServerDef, ServerKind};
use crate::lsp::roots::{RootPathMode, ServerKey};
use crate::lsp::tsconfig_membership::TsconfigMembershipCache;

mod pyright;
mod sourcekit;
mod typescript_refresh;

/// The maximum number of scoped files one inspect opens for analysis. Opening a document
/// makes the server hold and analyze it, so a scope over a whole large tree
/// is bounded; files past the cap are reported as not examined, with a
/// count, rather than silently skipped.
pub(crate) const SCOPED_SWEEP_FILE_CAP: usize = 1000;

/// The most files whose diagnostic pull requests (`textDocument/diagnostic`)
/// are in flight at once. Enough to keep a language server working on several
/// files concurrently without queueing the whole scope behind one slow file.
const PULL_WINDOW: usize = 16;

const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Every how many polls the sweep looks again where the names of the files it
/// waits for lead (once a second). A link moved to another file meanwhile is
/// then waited for as that file.
const NAME_CHECK_POLLS: usize = 20;

/// Why a file the sweep opened still has no report when the budget ran out.
use super::diagnostics_category::current_content_unverified_reason as no_publish_reason;

/// Why a scoped file is unknown when its document is open in a server, the
/// file changed on disk since AFT last sent the server its text, and sending
/// the current text failed (the file is not valid UTF-8 text, or the server
/// rejected the change). The server's analysis describes the older text.
fn drift_resync_failed_reason() -> String {
    format!("changed on disk since the server last analyzed it, and AFT could not send it the current text{}", aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", ""))
}

fn analysis_progress_pending_reason() -> String {
    format!("analysis_progress_pending: the server has not completed analysis of its published reports{}", aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", ""))
}

/// Why Rust files are incomplete while rust-analyzer's check of the current
/// files is running, or was expected and never began.
pub(crate) fn still_checking_reason() -> String {
    format!("still checking: rust-analyzer's cargo check of the current files had not finished within the inspect budget, so compiler errors may be missing or out of date{}", aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", ""))
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_resync_failure_reason() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let inspect = if bare { "inspect" } else { "aft_inspect" };
            assert_eq!(super::drift_resync_failed_reason(), format!("changed on disk since the server last analyzed it, and AFT could not send it the current text; retry {inspect}"), "{catalog}");
        });
    }
}

/// The servers that would analyze `file`, keyed the way the language-server
/// manager keys running servers (server kind plus workspace root).
pub(crate) fn producer_keys_for_file(
    file: &Path,
    config: &Config,
    project_root: &Path,
    approved_folders: &[PathBuf],
) -> Vec<ServerKey> {
    if aft_base::cloud_files::require_local(file)
        .is_err_and(|error| aft_base::cloud_files::is_cloud_only_error(&error))
    {
        return Vec::new();
    }
    servers_for_file(file, config)
        .into_iter()
        .filter_map(|def| {
            producer_key_for_server(file, config, project_root, approved_folders, def)
        })
        .collect()
}

pub(super) fn producer_key_for_server(
    file: &Path,
    config: &Config,
    project_root: &Path,
    approved_folders: &[PathBuf],
    def: ServerDef,
) -> Option<ServerKey> {
    let root = def.workspace_root_with_approved_folders(
        file,
        config.project_root.as_deref().or(Some(project_root)),
        approved_folders,
        RootPathMode::Resolve,
    )?;
    Some(ServerKey {
        kind: def.kind,
        root,
    })
}

/// What the sweep did, so uncovered scoped files can be given the right
/// cause and the summary can say how many files were examined.
#[derive(Debug, Default)]
pub(crate) struct ScopedSweep {
    requested_content: HashMap<(PathBuf, ServerKey), [u8; 32]>,
    pyright_expected_pulls: HashMap<ServerKey, usize>,
    /// Explicit per-file results take precedence over that server's previously
    /// published diagnostics, even if the request failed. TypeScript results
    /// are used only for this sweep; Python pulls also update the diagnostics
    /// store used by status and alert consumers.
    pub(crate) requested_reports:
        HashMap<(PathBuf, ServerKey), Result<Vec<StoredDiagnostic>, String>>,
    /// Scoped files that at least one running producer handles, including
    /// files past the cap. Used to report coverage without counting any file
    /// twice when a saved check also covers it.
    pub(crate) eligible_files: Vec<PathBuf>,
    /// Eligible files past the cap, with the producer that would have
    /// analyzed each.
    pub(crate) not_examined: HashMap<PathBuf, ServerKey>,
    /// Examined files for which no new diagnostic report arrived before the
    /// budget ran out, with the producer and the reason.
    pub(crate) unanswered: HashMap<PathBuf, (ServerKey, String)>,
    /// Files whose rust-analyzer pull failed and no retry answered it. A
    /// compiler check does not include the editor diagnostics from that pull.
    pub(crate) failed_rust_pulls: HashSet<PathBuf>,
    /// rust-analyzer servers whose `cargo check` was still running (or had
    /// not started yet) when the budget ran out.
    pub(crate) still_checking: HashSet<ServerKey>,
    /// Documents this sweep opened, to close once diagnostics are read.
    opened: Vec<(PathBuf, Vec<ServerKey>)>,
    push_reports: Option<crate::lsp::event_ingress::ScopedReportLease>,
    pull_pause: Option<crate::lsp::manager::BackgroundDocumentPullPause>,
    deadline: Option<Instant>,
}

impl ScopedSweep {
    pub(crate) fn pyright_pull_covers_scope(&self, key: &ServerKey) -> bool {
        self.pyright_expected_pulls
            .get(key)
            .is_some_and(|expected| {
                *expected
                    == self
                        .requested_reports
                        .iter()
                        .filter(|((_, producer), result)| producer == key && result.is_ok())
                        .count()
            })
    }

    pub(crate) fn revalidate_requested_reports(&mut self) {
        for (key, result) in &mut self.requested_reports {
            if result.is_ok()
                && self.requested_content.get(key).is_none_or(|hash| {
                    Some(*hash) != crate::lsp::document::file_content_hash(&key.0)
                })
            {
                *result = Err(no_publish_reason().into());
            }
        }
    }
    /// Close documents within the sweep's remaining budget. Documents left
    /// open retain their synchronized versions, so the next request can resync
    /// changes rather than treating the server's old text as current.
    pub(crate) fn close_opened(&mut self, ctx: &dyn DiagnosticsHost) {
        self.push_reports = None;
        let opened = std::mem::take(&mut self.opened);
        if opened.is_empty() {
            return;
        }
        let manager = ctx.lsp_manager();
        let mut lsp = manager.lock();
        for (file, keys) in opened {
            if cancellation_requested() || self.deadline.is_some_and(|at| Instant::now() >= at) {
                break;
            }
            if let Err(err) = lsp.close_inspect_documents(&file, &keys) {
                crate::slog_debug!("scoped inspect could not close {}: {err}", file.display());
            }
        }
    }
}

fn cancellation_requested() -> bool {
    crate::executor::current_job_cancellation()
        .is_some_and(|token| token.cancel_requested_before_commit())
}

/// Lets a test see that a sweep has looked at a Rust server and found it
/// still checking. Counts are kept per workspace root, so tests running at
/// the same time with their own roots do not see each other's sweeps.
#[cfg(all(test, unix))]
pub(crate) mod test_observer {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::LazyLock;

    static RUST_WAITS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, usize>>> =
        LazyLock::new(Default::default);
    static PULL_WINDOWS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Vec<usize>>>> =
        LazyLock::new(Default::default);
    static WAIT_POLLS: LazyLock<parking_lot::Mutex<HashMap<PathBuf, Vec<usize>>>> =
        LazyLock::new(Default::default);

    pub(super) fn note_rust_wait(root: &Path) {
        *RUST_WAITS.lock().entry(root.to_path_buf()).or_default() += 1;
    }

    /// How many times a sweep found the Rust server at `root` still checking.
    pub(crate) fn rust_waits(root: &Path) -> usize {
        RUST_WAITS.lock().get(root).copied().unwrap_or_default()
    }

    pub(super) fn note_pull_window(root: &Path, requests: usize) {
        PULL_WINDOWS
            .lock()
            .entry(root.to_path_buf())
            .or_default()
            .push(requests);
    }

    /// How many pulls each window sent to the server at `root` before it
    /// waited for a reply.
    pub(crate) fn pull_windows(root: &Path) -> Vec<usize> {
        PULL_WINDOWS.lock().get(root).cloned().unwrap_or_default()
    }

    pub(super) fn note_wait_poll(project_root: &Path, lookups: usize) {
        WAIT_POLLS
            .lock()
            .entry(project_root.to_path_buf())
            .or_default()
            .push(lookups);
    }

    /// How often each poll for the reports of the project at `project_root`
    /// asked the filesystem where a waited-for file's name leads.
    pub(crate) fn wait_polls(project_root: &Path) -> Vec<usize> {
        WAIT_POLLS
            .lock()
            .get(project_root)
            .cloned()
            .unwrap_or_default()
    }
}

/// An open document whose server is to push a report.
struct AwaitedReport {
    file: PathBuf,
    key: ServerKey,
    /// The path the report is kept under, as `file` led when it was opened.
    report_path: PathBuf,
    /// The epoch of the report stored before the file was opened. Only a
    /// later one describes the opened text.
    epoch_before: Option<u64>,
}

impl AwaitedReport {
    fn new(lsp: &LspManager, file: PathBuf, key: ServerKey, epoch_before: Option<u64>) -> Self {
        Self {
            report_path: lsp.report_path(&file),
            file,
            key,
            epoch_before,
        }
    }

    /// Whether the report has yet to arrive, to settle (by `through`) or to be
    /// certified. Resolving a name asks the filesystem while the manager is
    /// locked, so while nothing new is kept under the known path, that happens
    /// only with `check_name`. A report is always taken by the file's name, for
    /// the document and the content that the name leads to now.
    fn is_pending(&self, lsp: &LspManager, through: Instant, check_name: bool) -> bool {
        let Self {
            file,
            key,
            report_path,
            epoch_before,
        } = self;
        let is_new = |epoch: Option<u64>| {
            epoch.is_some_and(|epoch| epoch_before.is_none_or(|before| epoch > before))
        };
        if !lsp.has_client(key) {
            return false;
        }
        if !check_name && !is_new(lsp.diagnostic_epoch_at(key, report_path)) {
            return true;
        }
        lsp.push_settles_at(key, file)
            .is_some_and(|at| at > through)
            || !is_new(lsp.diagnostic_epoch(key, file))
            || (!lsp.analysis_progress_certifies_file(key, file)
                && lsp
                    .failed_diagnostic_producer(file, |producer| producer == key)
                    .is_none())
    }
}

/// A pulled report: the server's diagnostics for the file and the hash of
/// the content they describe. The hash is read together with the rows
/// because restarting the same server later in the sweep (after another
/// file's checker crash) clears every report it stored.
type PulledReport = (Vec<StoredDiagnostic>, Option<[u8; 32]>);

fn pulled_report(
    lsp: &crate::lsp::manager::LspManager,
    key: &ServerKey,
    file: &Path,
) -> Option<PulledReport> {
    let rows = lsp.server_file_diagnostics(key, file)?;
    Some((rows, lsp.report_content_hash(key, file)))
}

type PullResult = Result<(PullFileOutcome, Option<PulledReport>), crate::lsp::LspError>;

/// Pull one server's diagnostics for an open document. See
/// [`pull_window_unlocked`].
fn pull_unlocked(
    ctx: &dyn DiagnosticsHost,
    key: &ServerKey,
    file: &Path,
    deadline: Instant,
) -> PullResult {
    pull_window_unlocked(ctx, &[(file, key)], deadline)
        .pop()
        .expect("one request has one result")
}

/// Pull the diagnostics of several open documents together: send every
/// request, then take the replies in the same order. Callers pass at most
/// [`PULL_WINDOW`] requests. The manager lock is held only to send a request
/// and to store a reply, never while a server works on one, which can take
/// seconds. Returns each request's outcome and, when a report was stored, that
/// server's report for the file.
fn pull_window_unlocked(
    ctx: &dyn DiagnosticsHost,
    requests: &[(&Path, &ServerKey)],
    deadline: Instant,
) -> Vec<PullResult> {
    let manager = ctx.lsp_manager();
    let sent = requests
        .iter()
        .map(|(file, key)| manager.lock().begin_document_pull(key, file, deadline))
        .collect::<Vec<_>>();
    #[cfg(all(test, unix))]
    if let Some((_, key)) = requests.first() {
        test_observer::note_pull_window(&key.root, requests.len());
    }
    sent.into_iter()
        .zip(requests)
        .map(|(pull, (file, key))| -> PullResult {
            let pull = pull?.wait();
            crate::tool_progress::report();
            let mut lsp = manager.lock();
            let outcome = lsp.finish_document_pull(pull);
            let report = matches!(
                outcome,
                PullFileOutcome::Full { .. } | PullFileOutcome::Unchanged
            )
            .then(|| pulled_report(&lsp, key, file))
            .flatten();
            Ok((outcome, report))
        })
        .collect()
}

/// Why a file whose pull failed with `failure` stays unknown.
fn failed_pull_reason(failure: &str, deadline: Instant) -> String {
    if Instant::now() >= deadline {
        no_publish_reason().to_string()
    } else {
        format!(
            "the server did not answer the diagnostics request within the inspect budget ({failure}){}", aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", "")
        )
    }
}

/// The new server's answer for `file`: its diagnostics (`None` when the pull
/// succeeded but stored no report), or why there is none.
type Repull = Result<Option<PulledReport>, String>;

/// Restart the server `key` when its checker keeps reporting a crash on `file`
/// (see `LspManager::restart_after_checker_crash`), then ask the new server.
/// `None` when no restart was made, so the caller retries as usual.
fn repull_after_checker_crash(
    ctx: &dyn DiagnosticsHost,
    config: &Config,
    sweep: &mut ScopedSweep,
    key: &ServerKey,
    file: &Path,
    deadline: Instant,
) -> Option<Repull> {
    if !ctx
        .lsp_manager()
        .lock()
        .restart_after_checker_crash(key, file, config)
    {
        return None;
    }
    Some(repull_on_new_server(
        ctx, config, sweep, key, file, deadline,
    ))
}

/// Wait for the server that replaced `key` after a checker crash (starting
/// it once a language-server slot is free), open `file` in it (the new
/// process has no open documents), and pull once.
fn repull_on_new_server(
    ctx: &dyn DiagnosticsHost,
    config: &Config,
    sweep: &mut ScopedSweep,
    key: &ServerKey,
    file: &Path,
    deadline: Instant,
) -> Repull {
    let manager = ctx.lsp_manager();
    if !start_replacement_unlocked(|| manager.lock(), key, file, config, deadline) {
        return Err(if manager.lock().server_is_starting(key) {
            START_IN_PROGRESS_REASON.into()
        } else {
            no_publish_reason().into()
        });
    }
    match manager
        .lock()
        .open_document_for_servers(file, std::slice::from_ref(key))
    {
        Ok(opened) if !opened.is_empty() => sweep.opened.push((file.to_path_buf(), opened)),
        Ok(_) => {}
        Err(err) => return Err(format!("could not open the file for analysis: {err}")),
    }
    // Pyright registers its document-diagnostics provider only after its
    // startup has finished, so the new server can decline a pull at first.
    // Wait for the registration within the budget, as the rest of the sweep
    // does for a late registration, instead of taking the refusal as final.
    loop {
        let registered = {
            let mut lsp = manager.lock();
            lsp.drain_events();
            lsp.server_supports_pull_for_file(key, file)
        };
        if registered {
            match pull_unlocked(ctx, key, file, deadline) {
                Ok((PullFileOutcome::Full { .. } | PullFileOutcome::Unchanged, diagnostics)) => {
                    return Ok(diagnostics)
                }
                Ok((PullFileOutcome::PullNotSupported, _)) => {}
                Ok((PullFileOutcome::RequestFailed { reason }, _)) => return Err(reason),
                Ok((other, _)) => return Err(format!("{other:?}")),
                Err(err) => return Err(err.to_string()),
            }
        }
        let now = Instant::now();
        if now >= deadline || cancellation_requested() {
            return Err(no_publish_reason().into());
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(now)));
    }
}

/// Ask the running `producers` to analyze the scoped `candidates` and wait,
/// until `deadline`, for their reports. Only servers in `producers` are
/// used; none is started here.
pub(crate) fn sweep_scoped_files(
    ctx: &dyn DiagnosticsHost,
    config: &Config,
    project_root: &Path,
    candidates: &[PathBuf],
    producers: &[ServerKey],
    covered_by_saved_check: impl Fn(&ServerKey, &Path) -> bool,
    deadline: Instant,
) -> ScopedSweep {
    sweep_scoped_files_in_pass(
        ctx,
        config,
        project_root,
        &[],
        candidates,
        producers,
        covered_by_saved_check,
        deadline,
        None,
        false,
    )
}

pub(crate) fn sweep_scoped_files_in_pass(
    ctx: &dyn DiagnosticsHost,
    config: &Config,
    project_root: &Path,
    approved_folders: &[PathBuf],
    candidates: &[PathBuf],
    producers: &[ServerKey],
    covered_by_saved_check: impl Fn(&ServerKey, &Path) -> bool,
    deadline: Instant,
    mut pass_files: Option<&mut HashSet<PathBuf>>,
    refresh_typescript_projects: bool,
) -> ScopedSweep {
    let manager = ctx.lsp_manager();
    let mut sweep = ScopedSweep {
        deadline: Some(deadline),
        ..ScopedSweep::default()
    };
    let producers: HashSet<&ServerKey> = producers.iter().collect();
    if producers.is_empty() {
        return sweep;
    }

    // The cap applies to the file iterator: files past it are only counted
    // and attributed, never opened.
    let mut tsconfig_membership = TsconfigMembershipCache::new();
    let rust_ready = {
        let lsp = manager.lock();
        producers
            .iter()
            .filter(|key| {
                key.kind == ServerKind::Rust && lsp.has_client(key) && !lsp.server_is_warming(key)
            })
            .copied()
            .collect::<HashSet<_>>()
    };
    let mut eligible = candidates.iter().filter_map(|file| {
        let keys = producer_keys_for_file(file, config, project_root, approved_folders)
            .into_iter()
            .filter(|key| {
                producers.contains(key)
                    && (!covered_by_saved_check(key, file) || rust_ready.contains(key))
                    && !tsconfig_membership.excludes_producer(file, key)
            })
            .collect::<Vec<_>>();
        (!keys.is_empty()).then(|| (file.clone(), keys))
    });
    let mut over_pass_cap = Vec::new();
    let selected = eligible
        .by_ref()
        .filter(|(file, keys)| {
            if let Some(files) = &mut pass_files {
                if files.len() == SCOPED_SWEEP_FILE_CAP && !files.contains(file) {
                    over_pass_cap.push((file.clone(), keys[0].clone()));
                    return false;
                }
                files.insert(file.clone());
            }
            true
        })
        .take(SCOPED_SWEEP_FILE_CAP)
        .collect::<Vec<_>>();
    let rust_needing_compiler = selected
        .iter()
        .flat_map(|(file, keys)| {
            keys.iter()
                .filter(|key| key.kind == ServerKind::Rust && !covered_by_saved_check(key, file))
        })
        .cloned()
        .collect::<HashSet<_>>();
    let mut involved: HashSet<ServerKey> = selected
        .iter()
        .flat_map(|(_, keys)| keys.iter().cloned())
        .collect();
    for (file, keys) in eligible {
        involved.extend(keys.iter().cloned());
        sweep.not_examined.insert(file, keys[0].clone());
    }
    involved.extend(over_pass_cap.iter().map(|(_, key)| key.clone()));
    sweep.not_examined.extend(over_pass_cap);
    sweep.eligible_files = selected
        .iter()
        .map(|(file, _)| file.clone())
        .chain(sweep.not_examined.keys().cloned())
        .collect();
    if sweep.eligible_files.is_empty() {
        return sweep;
    }
    if selected.iter().flat_map(|(_, keys)| keys).any(|key| {
        matches!(key.kind, ServerKind::Python)
            || matches!(&key.kind, ServerKind::Custom(id) if id.as_ref() == "basedpyright")
    }) {
        let mut pause = manager.lock().pause_background_document_pulls();
        let idle = pause.wait_until_idle(deadline);
        sweep.pull_pause = Some(pause);
        if !idle {
            for (file, keys) in &selected {
                sweep.unanswered.insert(
                    file.clone(),
                    (
                        keys[0].clone(),
                        format!(
                            "background document diagnostics are still in flight{}",
                            aft_base::host_tool_names::reply_tool_hint(
                                "aft_inspect",
                                "; retry ",
                                ""
                            )
                        ),
                    ),
                );
            }
            return sweep;
        }
    }
    // Watcher changes still queued for the manager lock (an edit made by
    // another program, say) have not reached the servers, which would
    // otherwise be read as if they had analyzed the files as they are now.
    ctx.forward_queued_watcher_changes();
    let typescript_refresh = if refresh_typescript_projects {
        typescript_refresh::prepare(
            &manager,
            &selected,
            &tsconfig_membership,
            project_root,
            approved_folders,
            deadline,
            &mut sweep,
        )
    } else {
        typescript_refresh::Refreshes::default()
    };
    let pyright_refresh = pyright::Refreshes::prepare(
        &manager,
        &selected,
        project_root,
        approved_folders,
        deadline,
    );
    // Reserve time after the last diagnostic response to check the inputs again.
    let typescript_recheck_deadline = pyright_refresh.work_deadline(deadline);
    let deadline = typescript_refresh.work_deadline(typescript_recheck_deadline);
    sourcekit::IndexCertificates::synchronize(ctx, &selected, deadline);
    // A check an earlier request expected and that never began is asked for
    // again now, so it can run while the files are opened.
    let (mut push_reports, sourcekit) = {
        let mut lsp = manager.lock();
        // Apply queued compiler pushes first, so the files whose compiler
        // errors could not be matched to their content are known below.
        lsp.drain_events();
        for key in &rust_needing_compiler {
            lsp.rearm_unreported_rust_check(key);
        }
        (
            lsp.scoped_report_lease(),
            sourcekit::IndexCertificates::capture(&lsp, &involved),
        )
    };

    // Deliver all document bodies before starting expensive analysis requests.
    // Otherwise a server busy analyzing an earlier pull can stop reading stdin
    // and make a later large didOpen exceed the bounded transport write budget.
    // A server answers pulls concurrently, so waiting for one
    // reply before sending the next request made a scope of a few hundred
    // files spend the whole budget on round trips. The manager lock is taken
    // per step and never held while a server works on a pull, so other
    // requests (a concurrent `read`, another tool call) are not held off.
    let mut waiting: Vec<AwaitedReport> = Vec::new();
    let mut pulled: Vec<(PathBuf, ServerKey, PulledReport)> = Vec::new();
    // First pulls that have to wait for a compiler check, each with what it
    // waits for.
    let mut deferred_pulls: Vec<(PathBuf, ServerKey, Option<u64>, String)> = Vec::new();
    let mut retry_pulls: Vec<(PathBuf, ServerKey, Option<u64>, String)> = Vec::new();
    let mut recheck: HashMap<ServerKey, PathBuf> = HashMap::new();
    let mut late_registrations = HashSet::new();
    let mut to_pull = Vec::new();
    for (file, keys) in &selected {
        if Instant::now() >= deadline || cancellation_requested() {
            for key in keys {
                sweep
                    .unanswered
                    .insert(file.clone(), (key.clone(), no_publish_reason().to_string()));
            }
            continue;
        }
        let mut lsp = manager.lock();
        // Apply already queued reports and progress before recording the
        // diagnostic epochs and opening the next document.
        lsp.drain_events();
        // Reserve before resync or didOpen: a push can arrive as soon as the
        // message reaches the server, even while the manager is still locked.
        lsp.reserve_scoped_reports_for_file(&mut push_reports, file, keys, SCOPED_SWEEP_FILE_CAP);
        // A document left open (by an AFT edit, say) still holds the text
        // the server was last sent. When the file changed on disk since, send
        // the current text first, so the decisions below are about the
        // file as it is. If that fails the server analyzes old text, so the
        // file is reported unknown rather than certified from it.
        let keys = keys
            .iter()
            .filter(|key| {
                if pyright_refresh.failed(key) || typescript_refresh.failed(key) {
                    return false;
                }
                if lsp
                    .refresh_sourcekit_document_after_index(key, file)
                    .is_ok()
                    && lsp
                        .resync_drifted_document(file, std::slice::from_ref(*key))
                        .is_ok()
                {
                    true
                } else {
                    sweep
                        .unanswered
                        .insert(file.clone(), ((*key).clone(), drift_resync_failed_reason()));
                    sweep.requested_reports.insert(
                        (file.clone(), (*key).clone()),
                        Err(drift_resync_failed_reason()),
                    );
                    false
                }
            })
            .cloned()
            .collect::<Vec<_>>();
        let before = keys
            .iter()
            .map(|key| {
                (
                    key.clone(),
                    lsp.diagnostic_epoch(key, file),
                    lsp.document_is_open_in(key, file),
                )
            })
            .collect::<Vec<_>>();
        let opened = match lsp.open_document_for_servers(file, &keys) {
            Ok(opened) => opened,
            Err(err) => {
                for key in keys {
                    sweep.unanswered.insert(
                        file.clone(),
                        (
                            key.clone(),
                            format!("could not open the file for analysis: {err}"),
                        ),
                    );
                }
                continue;
            }
        };
        crate::tool_progress::report();
        if !opened.is_empty() {
            sweep.opened.push((file.clone(), opened));
        }
        for (key, epoch_before, was_open) in before {
            if !lsp.has_client(&key) {
                continue;
            }
            // A document that was already open is analyzed continuously
            // (an edit opened it, for example); its current report is
            // live and is read as it stands. For a server that answers
            // pulls that holds only for a report that describes the open
            // text: a pulled one (AFT's own edits mark it stale) or a push
            // carrying the open document's version. An unversioned push (a
            // late clearing reply to an earlier close, for example) proves
            // neither, so the server is asked again.
            // rust-analyzer answering pulls is asked again even then: it
            // analyzes a document only when asked, so its stored report can
            // predate an edit to another file (removing a struct field the
            // document still sets, for example). A document opened now
            // needs a report newer than whatever was stored before (a
            // `cargo check` result, or an older analysis).
            let pulls = lsp.server_supports_pull_for_file(&key, file);
            if matches!(key.kind, ServerKind::TypeScript(_)) && !pulls {
                to_pull.push((file.clone(), key, epoch_before));
                continue;
            }
            if !pulls {
                lsp.ensure_document_reopen_barrier(&key, file);
            }
            let repull_open = pulls
                && (matches!(key.kind, ServerKind::Rust | ServerKind::Python)
                    || matches!(&key.kind, ServerKind::Custom(id) if id.as_ref() == "basedpyright"));
            let live_report = if pulls {
                lsp.has_report_for_open_document(&key, file)
            } else {
                lsp.has_diagnostic_report_for_server_file(&key, file)
            };
            if was_open && !repull_open && live_report {
                continue;
            }
            if !pulls {
                if matches!(key.kind, ServerKind::Python)
                    || matches!(&key.kind, ServerKind::Custom(id) if id.as_ref() == "basedpyright")
                {
                    late_registrations.insert((file.clone(), key.clone()));
                }
                waiting.push(AwaitedReport::new(&lsp, file.clone(), key, epoch_before));
                continue;
            }
            // The compiler errors rust-analyzer last pushed for this file
            // could not be matched to its content (it was not open when the
            // check published them), so the pulled report would lack them.
            // Ask for a new check once every document is open, whose results
            // then carry document versions, and pull after it.
            let needs_compiler =
                key.kind == ServerKind::Rust && !covered_by_saved_check(&key, file);
            if needs_compiler && lsp.rust_compiler_report_unproven(&key, file) {
                // A certification still running can prove these rows. A new
                // check would supersede it, so wait for it as for a running
                // check instead of asking for one.
                if !lsp.rust_certification_pending(&key) {
                    recheck.entry(key.clone()).or_insert_with(|| file.clone());
                }
                deferred_pulls.push((
                    file.clone(),
                    key,
                    epoch_before,
                    no_publish_reason().to_string(),
                ));
                continue;
            }
            // A pull sent before rust-analyzer processes a watched-file
            // change can succeed with the old native analysis, not only
            // be cancelled. Request it after the current compiler check
            // settles, when the analyzer has processed the change/save.
            if needs_compiler && lsp.rust_check_state(&key) != RustCheckState::Current {
                deferred_pulls.push((
                    file.clone(),
                    key,
                    epoch_before,
                    "native analysis is waiting for the current cargo check".to_string(),
                ));
                continue;
            }
            to_pull.push((file.clone(), key, epoch_before));
        }
    }
    // One save per server is enough: the check covers the whole workspace,
    // and each further save would restart the check it asked for.
    for (key, file) in recheck {
        if !manager.lock().request_rust_check(&key, &file) {
            crate::slog_debug!(
                "scoped inspect could not ask rust-analyzer to check {} again",
                file.display()
            );
        }
    }
    for window in to_pull.chunks(PULL_WINDOW) {
        let mut in_flight = Vec::new();
        let mut typescript_in_flight = Vec::new();
        for (file, key, epoch_before) in window {
            if Instant::now() >= deadline || cancellation_requested() {
                sweep
                    .unanswered
                    .insert(file.clone(), (key.clone(), no_publish_reason().to_string()));
                continue;
            }
            let mut lsp = manager.lock();
            if matches!(key.kind, ServerKind::TypeScript(_))
                && !lsp.server_supports_pull_for_file(key, file)
            {
                match lsp.begin_scoped_typescript_diagnostics(key, file, deadline) {
                    Ok(request) => typescript_in_flight.push((file.clone(), key.clone(), request)),
                    Err(error) => {
                        sweep.requested_reports.insert(
                            (file.clone(), key.clone()),
                            Err(
                                crate::lsp::typescript_diagnostics::CertificationFailure::from(
                                    error,
                                )
                                .to_string(),
                            ),
                        );
                    }
                }
                continue;
            }
            if matches!(key.kind, ServerKind::Python)
                || matches!(&key.kind, ServerKind::Custom(id) if id.as_ref() == "basedpyright")
            {
                sweep.requested_reports.insert(
                    (file.clone(), key.clone()),
                    Err(format!(
                        "document diagnostics request has not completed{}",
                        aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", "")
                    )),
                );
            }
            match lsp.begin_document_pull(key, file, deadline) {
                Ok(pull) => in_flight.push((file.clone(), key.clone(), *epoch_before, pull)),
                Err(error) => {
                    if key.kind == ServerKind::Rust {
                        sweep.failed_rust_pulls.insert(file.clone());
                    }
                    retry_pulls.push((file.clone(), key.clone(), *epoch_before, error.to_string()))
                }
            }
        }
        for (file, key, request) in typescript_in_flight {
            let reply = request.wait();
            #[cfg(all(test, unix))]
            super::test_support::after_typescript_reply_for_test();
            let result = manager
                .lock()
                .finish_scoped_typescript_diagnostics(reply)
                .map(|(hash, diagnostics)| {
                    sweep
                        .requested_content
                        .insert((file.clone(), key.clone()), hash);
                    diagnostics
                });
            sweep
                .requested_reports
                .insert((file, key), result.map_err(|error| error.to_string()));
        }
        for (file, key, epoch_before, pull) in in_flight {
            let pull = pull.wait();
            let outcome = {
                let mut lsp = manager.lock();
                let outcome = lsp.finish_document_pull(pull);
                let diagnostics = matches!(
                    outcome,
                    PullFileOutcome::Full { .. } | PullFileOutcome::Unchanged
                )
                .then(|| pulled_report(&lsp, &key, &file))
                .flatten();
                (outcome, diagnostics)
            };
            match outcome {
                (PullFileOutcome::Full { .. } | PullFileOutcome::Unchanged, diagnostics) => {
                    if let Some(diagnostics) = diagnostics {
                        pulled.push((file, key, diagnostics));
                    }
                }
                // The server declined the pull for this file; it pushes
                // instead, which the wait below collects.
                (PullFileOutcome::PullNotSupported | PullFileOutcome::PartialNotSupported, _) => {
                    waiting.push(AwaitedReport::new(&manager.lock(), file, key, epoch_before));
                }
                (PullFileOutcome::RequestFailed { reason }, _)
                    if reason.starts_with("pull_rejected_push_fallback") =>
                {
                    waiting.push(AwaitedReport::new(&manager.lock(), file, key, epoch_before));
                }
                // Usually a timeout while the server is busy (for example
                // compiling for `cargo check`). A server that answers pulls
                // may push nothing for the file, so waiting for a push is not
                // enough: ask again once the wait below is over.
                (PullFileOutcome::RequestFailed { reason }, _) => {
                    if key.kind == ServerKind::Rust {
                        sweep.failed_rust_pulls.insert(file.clone());
                    }
                    retry_pulls.push((file, key, epoch_before, reason));
                }
            }
        }
    }

    let mut polls = 0usize;
    loop {
        // The last poll checks every name again before a file is reported as
        // having no report.
        let out_of_time = Instant::now() >= deadline || cancellation_requested();
        polls += 1;
        let check_names = out_of_time || polls.is_multiple_of(NAME_CHECK_POLLS);
        let (checking, unreported, analysis_pending, newly_registered) = {
            let mut lsp = manager.lock();
            lsp.drain_events();
            let through = Instant::now().min(deadline);
            let mut newly_registered = Vec::new();
            #[cfg(all(test, unix))]
            let lookups_before = crate::lsp::manager::lookup_path::lookups_for_test();
            waiting.retain(|awaited| {
                let (file, key) = (&awaited.file, &awaited.key);
                if late_registrations.contains(&(file.clone(), key.clone()))
                    && lsp.server_supports_pull_for_file(key, file)
                {
                    late_registrations.remove(&(file.clone(), key.clone()));
                    newly_registered.push((file.clone(), key.clone(), awaited.epoch_before));
                    return false;
                }
                awaited.is_pending(&lsp, through, check_names)
            });
            #[cfg(all(test, unix))]
            test_observer::note_wait_poll(
                project_root,
                crate::lsp::manager::lookup_path::lookups_for_test() - lookups_before,
            );
            let mut checking = Vec::new();
            let mut unreported = Vec::new();
            for key in &rust_needing_compiler {
                match lsp.rust_check_state(key) {
                    RustCheckState::Current => {}
                    RustCheckState::Running => checking.push(key.clone()),
                    // Not waited for: the check expected from it did not
                    // begin in time, so its results are unknown however long
                    // the sweep waits.
                    RustCheckState::Unreported => unreported.push(key.clone()),
                }
            }
            #[cfg(all(test, unix))]
            for key in &checking {
                test_observer::note_rust_wait(&key.root);
            }
            let analysis_pending = involved
                .iter()
                .filter(|key| {
                    // A current pull answers its file even when Pyright is
                    // still analyzing files outside the scope.
                    lsp.analysis_progress_authority(key) == Some("analysis_progress_pending")
                        && !pyright_refresh.pulls_answered(key, &pulled)
                })
                .cloned()
                .collect::<HashSet<_>>();
            (checking, unreported, analysis_pending, newly_registered)
        };
        if !newly_registered.is_empty() {
            // Registration may arrive after didOpen. Background refresh is
            // paused for this scope, so issue only these newly registered file
            // pulls here rather than waiting for a push that pull mode stopped.
            for window in newly_registered.chunks(PULL_WINDOW) {
                for (file, key, _) in window {
                    sweep.requested_reports.insert(
                        (file.clone(), key.clone()),
                        Err(format!(
                            "document diagnostics request has not completed{}",
                            aft_base::host_tool_names::reply_tool_hint(
                                "aft_inspect",
                                "; retry ",
                                ""
                            )
                        )),
                    );
                }
                let requests = window
                    .iter()
                    .map(|(file, key, _)| (file.as_path(), key))
                    .collect::<Vec<_>>();
                let results = pull_window_unlocked(ctx, &requests, deadline);
                for ((file, key, before), result) in window.iter().cloned().zip(results) {
                    match result {
                        Ok((
                            PullFileOutcome::Full { .. } | PullFileOutcome::Unchanged,
                            diagnostics,
                        )) => {
                            if let Some(diagnostics) = diagnostics {
                                pulled.push((file, key, diagnostics));
                            }
                        }
                        Ok((_, _)) => retry_pulls.push((
                            file,
                            key,
                            before,
                            "document pull not ready after registration".into(),
                        )),
                        Err(error) => retry_pulls.push((file, key, before, error.to_string())),
                    }
                }
            }
            continue;
        }
        if waiting.is_empty() && checking.is_empty() && analysis_pending.is_empty() {
            sweep.still_checking = unreported.into_iter().collect();
            break;
        }
        if out_of_time {
            for AwaitedReport { file, key, .. } in waiting {
                let lsp = manager.lock();
                if lsp
                    .push_settles_at(&key, &file)
                    .is_some_and(|at| at > deadline)
                {
                    // This request cannot use a report that settles after its budget.
                    sweep
                        .requested_reports
                        .insert((file.clone(), key.clone()), Err(no_publish_reason().into()));
                }
                let reason = if lsp.diagnostic_epoch(&key, &file).is_some()
                    && !lsp.analysis_progress_certifies_file(&key, &file)
                {
                    format!("analysis_progress_pending: the server has not completed analysis after didOpen{}", aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", ""))
                } else {
                    no_publish_reason().to_string()
                };
                sweep.unanswered.insert(file, (key, reason));
            }
            sweep.still_checking = checking.into_iter().chain(unreported).collect();
            for (file, keys) in &selected {
                if let Some(key) = keys.iter().find(|key| analysis_pending.contains(*key)) {
                    sweep.unanswered.insert(
                        file.clone(),
                        (key.clone(), analysis_progress_pending_reason()),
                    );
                }
            }
            break;
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }

    // The compiler checks these first pulls waited for have settled, or the
    // budget is over. They never waited for each other, so they go out together
    // like the first pulls above. All of them are for rust-analyzer.
    for window in deferred_pulls.chunks(PULL_WINDOW) {
        let asked = {
            let mut lsp = manager.lock();
            lsp.drain_events();
            window
                .iter()
                .filter(|(_, key, _, _)| lsp.has_client(key))
                .collect::<Vec<_>>()
        };
        if Instant::now() >= deadline || cancellation_requested() {
            for (file, key, _, waiting_for) in asked {
                sweep.unanswered.insert(
                    file.clone(),
                    (key.clone(), failed_pull_reason(waiting_for, deadline)),
                );
            }
            continue;
        }
        let requests = asked
            .iter()
            .copied()
            .map(|(file, key, _, _)| (file.as_path(), key))
            .collect::<Vec<_>>();
        let results = pull_window_unlocked(ctx, &requests, deadline);
        for ((file, key, epoch_before, _), result) in asked.into_iter().zip(results) {
            let failure = match result {
                Ok((PullFileOutcome::Full { .. } | PullFileOutcome::Unchanged, diagnostics)) => {
                    pulled.extend(diagnostics.map(|rows| (file.clone(), key.clone(), rows)));
                    continue;
                }
                Ok((PullFileOutcome::RequestFailed { reason }, _)) => reason,
                Ok((other, _)) => format!("{other:?}"),
                Err(error) => error.to_string(),
            };
            sweep.failed_rust_pulls.insert(file.clone());
            // One change to a file ends every pull in flight, and a slow server
            // can time out on the last ones of a window. Asked one at a time,
            // those files would have had their answer, so ask each once more.
            if manager.lock().has_client(key) {
                retry_pulls.push((file.clone(), key.clone(), *epoch_before, failure));
            } else {
                sweep.unanswered.insert(
                    file.clone(),
                    (key.clone(), failed_pull_reason(&failure, deadline)),
                );
            }
        }
    }

    // Ask again for the pulls that failed, with whatever budget is left. A
    // push normally answers the request too, but rust-analyzer in pull mode
    // pushes only compiler results. Those cannot settle a cancelled native
    // analysis request: retry it, or leave the file unknown if it fails again.
    for (file, key, epoch_before, first_failure) in retry_pulls {
        // A pull that ended because a crash restart replaced its server, and a
        // crash record that restarting the server can clear, are asked of the
        // new server instead.
        let in_budget = Instant::now() < deadline && !cancellation_requested();
        let repulled = if first_failure == RESTARTED_WHILE_PULLING_REASON {
            Some(if in_budget {
                repull_on_new_server(ctx, config, &mut sweep, &key, &file, deadline)
            } else {
                Err(START_IN_PROGRESS_REASON.into())
            })
        } else if in_budget {
            repull_after_checker_crash(ctx, config, &mut sweep, &key, &file, deadline)
        } else {
            None
        };
        if let Some(repulled) = repulled {
            match repulled {
                Ok(diagnostics) => pulled.extend(diagnostics.map(|rows| (file, key, rows))),
                Err(reason) => {
                    sweep.unanswered.insert(file, (key, reason));
                }
            }
            continue;
        }
        {
            let mut lsp = manager.lock();
            lsp.drain_events();
            if !lsp.has_client(&key) {
                continue;
            }
            let pushed_since = lsp
                .diagnostic_epoch(&key, &file)
                .is_some_and(|epoch| epoch_before.is_none_or(|before| epoch > before));
            if pushed_since && key.kind != ServerKind::Rust {
                continue;
            }
        }
        let retried = Instant::now() < deadline && !cancellation_requested();
        let failure = if retried {
            match pull_unlocked(ctx, &key, &file, deadline) {
                Ok((PullFileOutcome::Full { .. } | PullFileOutcome::Unchanged, diagnostics)) => {
                    if key.kind == ServerKind::Rust {
                        sweep.failed_rust_pulls.remove(&file);
                    }
                    if let Some(diagnostics) = diagnostics {
                        pulled.push((file, key, diagnostics));
                    }
                    continue;
                }
                Ok((PullFileOutcome::RequestFailed { reason }, _)) => reason,
                Ok((other, _)) => format!("{other:?}"),
                Err(err) => err.to_string(),
            }
        } else {
            first_failure
        };
        if retried && key.kind == ServerKind::Rust {
            sweep.failed_rust_pulls.insert(file.clone());
        }
        sweep
            .unanswered
            .insert(file, (key, failed_pull_reason(&failure, deadline)));
    }

    // rust-analyzer answers pulls with its own analysis and pushes its
    // `cargo check` results for the same file, and a push that arrived after
    // the pull replaced the pulled report in the store. Store both, now that
    // the check has had its chance to finish.
    if !pulled.is_empty() {
        let mut lsp = manager.lock();
        lsp.drain_events();
        for (file, key, (diagnostics, pulled_hash)) in pulled {
            if key.kind == ServerKind::Rust && lsp.has_client(&key) {
                // Compiler errors that still cannot be matched to the file's
                // content would be missing from the union, which would then
                // read as compiler-clean. Leave the file unknown instead.
                if !covered_by_saved_check(&key, &file)
                    && lsp.rust_compiler_report_unproven(&key, &file)
                {
                    sweep
                        .unanswered
                        .insert(file, (key, no_publish_reason().to_string()));
                    continue;
                }
                lsp.store_pull_push_union(&key, &file, diagnostics);
            } else if sweep
                .requested_reports
                .contains_key(&(file.clone(), key.clone()))
            {
                if let Some(hash) = lsp.report_content_hash(&key, &file).or(pulled_hash) {
                    sweep
                        .requested_content
                        .insert((file.clone(), key.clone()), hash);
                }
                sweep.requested_reports.insert((file, key), Ok(diagnostics));
            }
        }
    }
    typescript_refresh.finish(&manager, &mut sweep, typescript_recheck_deadline);
    pyright_refresh.finish(&manager, &selected, &mut sweep);
    for ((file, key), result) in &mut sweep.requested_reports {
        if result.is_err() {
            if let Some((_, reason)) = sweep
                .unanswered
                .get(file)
                .filter(|(unanswered, _)| unanswered == key)
            {
                *result = Err(reason.clone());
            }
        }
    }
    sourcekit.finish(ctx, &selected, &mut sweep);
    sweep.push_reports = Some(push_reports);
    sweep
}
