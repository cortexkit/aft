use std::collections::HashMap;
use std::fmt::Display;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const WARNING_WINDOW: Duration = Duration::from_secs(60);
const MAX_WARNING_KEYS: usize = 1024;
type WarningKey = (String, &'static str);
static WARNINGS: LazyLock<Mutex<HashMap<WarningKey, Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(in crate::subc) fn policy_unavailable(
    session: &str,
    path: &'static str,
    cause: impl Display,
) -> subc_protocol::ErrorBody {
    warn_policy_unavailable(session, path, cause);
    policy_unavailable_error()
}

pub(in crate::subc) fn policy_unavailable_error() -> subc_protocol::ErrorBody {
    subc_protocol::ErrorBody::new(
        "confine_policy_unavailable",
        "cannot read the scoped worker's confinement policy",
    )
}

pub(in crate::subc) fn warn_policy_unavailable(
    session: &str,
    path: &'static str,
    cause: impl Display,
) {
    if note_warning(session, path, Instant::now()) {
        crate::slog_warn!(
            "confinement policy unavailable: path={path} session={session:?} cause={:?}",
            cause.to_string(),
        );
    }
}

fn note_warning(session: &str, path: &'static str, now: Instant) -> bool {
    let mut warnings = WARNINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let key = (session.to_owned(), path);
    if let Some(last) = warnings.get_mut(&key) {
        if now.saturating_duration_since(*last) < WARNING_WINDOW {
            return false;
        }
        *last = now;
        return true;
    }
    if warnings.len() >= MAX_WARNING_KEYS {
        warnings.retain(|_, last| now.saturating_duration_since(*last) < WARNING_WINDOW);
        if warnings.len() >= MAX_WARNING_KEYS {
            let oldest = warnings
                .iter()
                .min_by_key(|(_, last)| *last)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                warnings.remove(&oldest);
            }
        }
    }
    warnings.insert(key, now);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_only_repeated_warnings_for_the_same_session_and_path() {
        let now = Instant::now();
        assert!(note_warning("warning-worker-one", "lookup", now));
        assert!(!note_warning("warning-worker-one", "lookup", now));
        assert!(note_warning("warning-worker-one", "permit_deadline", now));
        assert!(note_warning("warning-worker-two", "lookup", now));
        assert!(note_warning(
            "warning-worker-one",
            "lookup",
            now + WARNING_WINDOW
        ));
    }
}
