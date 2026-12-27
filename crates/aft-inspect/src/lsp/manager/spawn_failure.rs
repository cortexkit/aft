use super::*;

/// Classify a failure before a server process starts. A missing executable,
/// unsafe cache path or denied permission won't change on a retry; other I/O
/// errors may not recur.
pub(super) fn process_start_durability(error: &LspError) -> FailureDurability {
    match error {
        LspError::Io(io)
            if io.get_ref().is_some_and(|cause| {
                cause.is::<crate::lsp::client::RustAnalyzerCapacityExhausted>()
            }) =>
        {
            FailureDurability::Capacity
        }
        LspError::NotFound(_) | LspError::ServerNotReady(_) => FailureDurability::Permanent,
        LspError::Io(io)
            if matches!(
                io.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) =>
        {
            FailureDurability::Permanent
        }
        _ => FailureDurability::Transient,
    }
}

pub(super) fn log_spawn_failure(
    def: &ServerDef,
    key: &ServerKey,
    error: &LspError,
    durability: FailureDurability,
    now: Instant,
) {
    // Admission owns this warning because it can see which slots are held.
    if durability == FailureDurability::Capacity && matches!(error, LspError::ServerNotReady(_)) {
        return;
    }
    let capacity = match error {
        LspError::Io(io) => io.get_ref().and_then(|cause| {
            cause.downcast_ref::<crate::lsp::client::RustAnalyzerCapacityExhausted>()
        }),
        _ => None,
    };
    if let Some(capacity) = capacity {
        // Admission is daemon-wide, so separate managers for the same root
        // must share the log limit. Expire quiet roots instead of retaining
        // every checkout the daemon has ever seen.
        static LAST_LOG: std::sync::OnceLock<parking_lot::Mutex<HashMap<PathBuf, Instant>>> =
            std::sync::OnceLock::new();
        let mut last_log = LAST_LOG.get_or_init(Default::default).lock();
        last_log.retain(|_, at| now.saturating_duration_since(*at) < Duration::from_secs(3600));
        if last_log.contains_key(&key.root) {
            return;
        }
        last_log.insert(key.root.clone(), now);
        drop(last_log);
        tracing::info!(
            path = %key.root.display(), limit_count = capacity.cap, server_count = capacity.current,
            reason = "capacity",
            "rust-analyzer startup was deferred until another worker analyzer stops"
        );
    } else if durability == FailureDurability::Environment
        || matches!(error, LspError::TypeScriptSdkUnavailable(_))
        || matches!(error, LspError::ServerNotReady(reason) if reason.starts_with(NOT_IN_TYPESCRIPT_PROJECT))
        || (durability == FailureDurability::Permanent
            && typescript_sdk_error(&error.to_string(), ""))
    {
        tracing::warn!(
            path = %key.root.display(), server = %def.name, reason = "project_environment", error = %error,
            "language server did not start because of the project environment"
        );
    } else {
        let code = match error {
            LspError::Io(error) => Some(error.kind()),
            _ => None,
        };
        tracing::error!(path = %key.root.display(), server = %def.name,
            reason = ?durability, code = code.map(tracing::field::debug), error = %error,
            "language server process failed to start");
    }
}

pub(super) fn typescript_sdk_error(reason: &str, stderr_tail: &str) -> bool {
    use crate::lsp::environmental::{TS_LS5_NO_INSTALLATION, TS_LS6_NO_TSSERVER};

    [reason, stderr_tail]
        .iter()
        .any(|text| text.contains(TS_LS5_NO_INSTALLATION) || text.contains(TS_LS6_NO_TSSERVER))
}
