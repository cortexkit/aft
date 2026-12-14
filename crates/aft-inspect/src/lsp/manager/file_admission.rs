use super::{capacity::AdmissionRequest, *};
use crate::lsp::client::HANDSHAKE_REQUEST_TIMEOUT;

/// Start or join matching servers, releasing the manager mutex while waiting
/// for the shared startup completion.
pub fn ensure_server_for_file_detailed_unlocked<G>(
    lock: impl Fn() -> G,
    file: &Path,
    config: &Config,
) -> EnsureServerOutcomes
where
    G: std::ops::DerefMut<Target = LspManager>,
{
    ensure_servers(&lock, file, config, None)
}

/// Unlike an ordinary file operation, a diagnostic request waits for the
/// slot it is reclaiming. Its own activity does not prevent reclamation.
#[doc(hidden)]
pub fn ensure_diagnostic_servers_for_file_unlocked<G>(
    lock: impl Fn() -> G,
    file: &Path,
    config: &Config,
    activity: &DiagnosticsActivityGuard,
) -> EnsureServerOutcomes
where
    G: std::ops::DerefMut<Target = LspManager>,
{
    ensure_servers(&lock, file, config, Some(activity))
}

fn ensure_servers<G>(
    lock: &impl Fn() -> G,
    file: &Path,
    config: &Config,
    activity: Option<&DiagnosticsActivityGuard>,
) -> EnsureServerOutcomes
where
    G: std::ops::DerefMut<Target = LspManager>,
{
    let definitions = servers_for_file(file, config)
        .into_iter()
        .map(|def| {
            let key = server_key_for_definition(&def, file, config);
            (def, key)
        })
        .collect::<Vec<_>>();
    // Keep every server needed for the file, including those started earlier
    // in the loop, until the caller can collect their reports.
    let protected = activity.map(|_| {
        definitions
            .iter()
            .filter_map(|(_, key)| key.clone())
            .collect()
    });
    let request = activity
        .zip(protected.as_ref())
        .map(|(activity, protected)| AdmissionRequest::FileDiagnostics {
            activity,
            protected,
        });
    let mut outcomes = EnsureServerOutcomes::default();
    for (def, key) in definitions {
        let result = if let Some(key) = key {
            start_server(lock, &def, &key, file, config, request)
        } else {
            ServerAttemptResult::NoRootMarker {
                looked_for: def.root_markers.iter().map(|s| s.to_string()).collect(),
            }
        };
        if let ServerAttemptResult::Ok { server_key } = &result {
            outcomes.successful.push(server_key.clone());
        }
        outcomes.attempts.push(ServerAttempt {
            server_id: def.kind.id_str().to_string(),
            server_name: def.name.to_string(),
            result,
        });
    }
    outcomes
}

fn start_server<G>(
    lock: &impl Fn() -> G,
    def: &ServerDef,
    key: &ServerKey,
    file: &Path,
    config: &Config,
    request: Option<AdmissionRequest<'_>>,
) -> ServerAttemptResult
where
    G: std::ops::DerefMut<Target = LspManager>,
{
    let deadline = Instant::now() + HANDSHAKE_REQUEST_TIMEOUT + INITIALIZE_EXIT_WAIT;
    loop {
        let mut manager = lock();
        let start =
            manager.admit_file_server_start(def, key, file, config, request.is_some(), request);
        if let FileServerStart::Retiring { result, releases } = start {
            drop(manager);
            if releases.wait_for_release(deadline) && Instant::now() < deadline {
                continue;
            }
            return result;
        }
        let initial = manager.launch_file_server_start(key, start);
        let signal = manager.starting.get(key).map(|r| Arc::clone(&r.signal));
        drop(manager);
        return if let (ServerAttemptResult::InProgress { .. }, Some(signal)) = (&initial, signal) {
            wait_for_startup_outcome(lock, &signal, deadline).unwrap_or(initial)
        } else {
            initial
        };
    }
}

/// Wait through spawn and replay until a final startup outcome or the deadline.
pub(super) fn wait_for_startup_outcome<G>(
    lock: impl Fn() -> G,
    signal: &StartSignal,
    deadline: Instant,
) -> Option<ServerAttemptResult>
where
    G: std::ops::DerefMut<Target = LspManager>,
{
    loop {
        lock().publish_completed_starts();
        if let Some(outcome) = signal.outcome.lock().clone() {
            return Some(outcome);
        }
        if !signal.wait_until(deadline) {
            return None;
        }
    }
}

/// Join existing startups for a workspace diagnostics request without
/// starting servers for files the request has not opened.
pub fn wait_for_pending_startups_unlocked<G>(lock: impl Fn() -> G, scope: Option<&Path>) -> bool
where
    G: std::ops::DerefMut<Target = LspManager>,
{
    let deadline = Instant::now() + HANDSHAKE_REQUEST_TIMEOUT + INITIALIZE_EXIT_WAIT;
    let signals: Vec<_> = lock()
        .starting
        .iter()
        .filter(|(key, _)| {
            scope.is_none_or(|scope| key.root.starts_with(scope) || scope.starts_with(&key.root))
        })
        .map(|(_, reservation)| Arc::clone(&reservation.signal))
        .collect();
    signals
        .iter()
        .all(|signal| wait_for_startup_outcome(&lock, signal, deadline).is_some())
}
