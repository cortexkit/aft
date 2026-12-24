use std::collections::HashMap;
use std::ops::DerefMut;
use std::path::Path;
use std::time::Instant;

use super::manager::{LspManager, PostEditNotification, PostEditWaitOutcome, PreEditSnapshot};
use super::roots::ServerKey;

/// Wait for authoritative diagnostics for the versions returned by
/// `notify_file_changed_versioned`, using the snapshot taken before that notify.
/// Older cached reports and publications without a current-content proof cannot complete the wait.
///
/// The lock closure is used only for registration, polling, and collection;
/// channel waits never hold the manager mutex. The absolute deadline preserves
/// the caller's budget even if acquiring the manager takes time. Callers using
/// pull-only servers must request diagnostics before entering this helper.
pub fn wait_for_post_edit_diagnostics_unlocked<G>(
    lock: impl Fn() -> G,
    file_path: &Path,
    expected_versions: &[(ServerKey, i32)],
    pre_snapshot: &HashMap<ServerKey, PreEditSnapshot>,
    deadline: Instant,
) -> PostEditWaitOutcome
where
    G: DerefMut<Target = LspManager>,
{
    wait(
        lock,
        file_path,
        expected_versions,
        pre_snapshot,
        HashMap::new(),
        deadline,
    )
}

/// Wait for new notifications or a newer acknowledged sync of identical text.
#[doc(hidden)]
pub fn wait_for_post_edit_notification_unlocked<G>(
    lock: impl Fn() -> G,
    file_path: &Path,
    notification: PostEditNotification,
    mut pre_snapshot: HashMap<ServerKey, PreEditSnapshot>,
    deadline: Instant,
) -> PostEditWaitOutcome
where
    G: DerefMut<Target = LspManager>,
{
    for key in notification.reused_content.keys() {
        // A report may already exist for the reused version. Its version and
        // content proof must match, but the report need not be newly generated.
        pre_snapshot.remove(key);
    }
    let mut outcome = wait(
        lock,
        file_path,
        &notification.versions,
        &pre_snapshot,
        notification.reused_content,
        deadline,
    );
    outcome.pending_servers.extend(notification.superseded);
    outcome
}

fn wait<G>(
    lock: impl Fn() -> G,
    file_path: &Path,
    expected_versions: &[(ServerKey, i32)],
    pre_snapshot: &HashMap<ServerKey, PreEditSnapshot>,
    reused_content: HashMap<ServerKey, [u8; 32]>,
    deadline: Instant,
) -> PostEditWaitOutcome
where
    G: DerefMut<Target = LspManager>,
{
    let mut lsp = lock();
    let remaining = deadline.saturating_duration_since(Instant::now());

    // Register under the lock so an event consumed by another drain still wakes
    // this waiter after that drain updates the diagnostic store.
    let mut wait =
        lsp.start_post_edit_diagnostics_wait(file_path, expected_versions, pre_snapshot, remaining);
    wait.reused_content = reused_content;
    let mut event = None;
    loop {
        // Return a report under the lock that accepted it. If the lock were
        // released first, another drain could withdraw the report, for example
        // because Pyright re-registered its diagnostics provider, and the
        // server would look pending long before the deadline.
        if lsp.poll_post_edit_diagnostics_wait(&mut wait, event) || wait.deadline_reached() {
            return lsp.finish_post_edit_diagnostics_wait(wait);
        }
        drop(lsp);
        #[cfg(all(test, unix))]
        PARK_PROBE.with(|probe| {
            if let Some(probe) = probe.borrow().as_ref() {
                probe();
            }
        });
        event = wait.next_event();
        lsp = lock();
    }
}

#[cfg(all(test, unix))]
thread_local! {
    static PARK_PROBE: std::cell::RefCell<Option<Box<dyn Fn()>>> = const {
        std::cell::RefCell::new(None)
    };
}

#[cfg(all(test, unix))]
#[path = "fresh_wait_regression_tests.rs"]
mod tests;
