use super::{assert_config_write_lock_not_held, pinned_config_for, AppContext};
use crate::config::Config;
use crate::lsp::manager::{self, DiagnosticsActivityGuard, LspManager, PostEditWaitOutcome};
use crate::lsp::pending_changes::{queue_lsp_change, PendingLspChangeSlot};
use crate::lsp::roots::ServerKey;
use crate::lsp::server_start;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

struct RunningCollector(Arc<AtomicBool>);

impl Drop for RunningCollector {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct PostEditConfig {
    pinned: Option<Arc<Config>>,
    published: Arc<RwLock<Arc<Config>>>,
}

impl PostEditConfig {
    fn capture(ctx: &AppContext) -> Self {
        assert_config_write_lock_not_held();
        // Request pins are thread-local. Preserve the request's snapshot, but
        // don't take the publication lock on the caller's thread.
        Self {
            pinned: pinned_config_for(ctx.config_pin_key()),
            published: Arc::clone(&ctx.config),
        }
    }

    fn read(self) -> Arc<Config> {
        self.pinned.unwrap_or_else(|| {
            Arc::clone(
                &self
                    .published
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        })
    }
}

fn selection_pending() -> PostEditWaitOutcome {
    PostEditWaitOutcome {
        server_selection_pending: true,
        ..Default::default()
    }
}

fn resolve_post_edit_servers(
    manager: &parking_lot::Mutex<LspManager>,
    file: &Path,
    config: &Config,
) -> PostEditWaitOutcome {
    let mut matched = manager::expected_server_keys_for_file(file, config);
    if let Some(lsp) = manager.try_lock() {
        let open = lsp.open_document_alias_servers(file);
        if !open.is_empty() {
            matched = open;
        }
    } else if matched.is_empty() {
        // The real name may have no server even though a link is open.
        return selection_pending();
    }
    PostEditWaitOutcome {
        pending_servers: matched,
        ..Default::default()
    }
}

impl AppContext {
    /// Send a multi-file patch's final texts before requesting diagnostics.
    /// A push-only server can analyze an importer as soon as it receives its
    /// update, so the caller re-notifies each file through the normal collector
    /// only after this pass has synced all its dependencies.
    #[doc(hidden)]
    pub fn lsp_prime_patch_diagnostics(&self, files: &[(&Path, &str)], deadline: Instant) -> bool {
        let captured_at = Instant::now();
        if captured_at >= deadline
            || self
                .lsp_post_edit_worker_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return false;
        }

        let running = RunningCollector(Arc::clone(&self.lsp_post_edit_worker_running));
        let activity = Arc::clone(&self.lsp_diagnostics_activity);
        let config = PostEditConfig::capture(self);
        let manager = Arc::clone(&self.lsp_manager);
        let mut captured_files = Vec::with_capacity(files.len());
        for &(path, content) in files {
            if Instant::now() >= deadline {
                return false;
            }
            captured_files.push((path.to_path_buf(), content.to_owned()));
        }
        let caller = server_start::current();
        let (tx, rx) = crossbeam_channel::bounded(1);
        if let Err(error) = std::thread::Builder::new()
            .name("aft-lsp-patch-prime".into())
            .spawn(move || {
                let _caller = server_start::enter(caller);
                let _activity = DiagnosticsActivityGuard::begin(&activity);
                let ready = prime_patch_files(
                    &manager,
                    &config.read(),
                    &captured_files,
                    captured_at,
                    deadline,
                );
                drop(running);
                let _ = tx.try_send(ready);
            })
        {
            crate::slog_warn!("could not start patch LSP sync: {error}");
            return false;
        }
        rx.recv_deadline(deadline).unwrap_or(false)
    }

    /// Notify matching LSP servers of the edit and wait, within `timeout`, for
    /// diagnostics proved fresh against the version sent to each server.
    pub fn lsp_notify_and_collect_diagnostics(
        &self,
        file_path: &Path,
        content: &str,
        timeout: Duration,
    ) -> PostEditWaitOutcome {
        if server_start::refused() {
            // A running server hears about the edit as it does about any
            // other, but this caller gets no analysis from it.
            self.lsp_notify_file_changed(file_path, content);
            let mut outcome =
                resolve_post_edit_servers(&self.lsp_manager, file_path, &self.config());
            outcome.not_for_this_caller = !outcome.pending_servers.is_empty();
            outcome.pending_servers.clear();
            return outcome;
        }
        // Text copying and thread creation consume the same budget as the
        // wait; neither starts a new timer before the reply is received.
        let captured_at = Instant::now();
        let deadline = captured_at + timeout.min(Duration::from_secs(10));
        if timeout.is_zero()
            || self
                .lsp_post_edit_worker_running
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            let config = self.config();
            let pending = resolve_post_edit_servers(&self.lsp_manager, file_path, &config);
            if !pending.complete() {
                queue_lsp_change(
                    &self.lsp_manager,
                    &self.lsp_pending_change_slot,
                    config,
                    |pending| pending.queue_document(file_path, !timeout.is_zero()),
                );
            }
            return pending;
        }

        let running = RunningCollector(Arc::clone(&self.lsp_post_edit_worker_running));
        let activity = Arc::clone(&self.lsp_diagnostics_activity);
        let config = PostEditConfig::capture(self);
        let manager = Arc::clone(&self.lsp_manager);
        let slot = Arc::clone(&self.lsp_pending_change_slot);
        let file_path = file_path.to_path_buf();
        let content = content.to_owned();
        let caller = server_start::current();
        #[cfg(test)]
        let before_selection = super::post_edit_diagnostics_tests::take_before_server_selection();
        let (pending_tx, pending_rx) = crossbeam_channel::bounded(1);
        let (tx, rx) = crossbeam_channel::bounded(1);
        if let Err(err) = std::thread::Builder::new()
            .name("aft-lsp-post-edit".into())
            .spawn(move || {
                let _caller = server_start::enter(caller);
                let _activity = DiagnosticsActivityGuard::begin(&activity);
                let config = config.read();
                #[cfg(test)]
                if let Some(before_selection) = before_selection {
                    before_selection();
                }
                let pending = resolve_post_edit_servers(&manager, &file_path, &config);
                if Instant::now() < deadline {
                    // A completed selection that found no servers is known too.
                    let _ = pending_tx.try_send(pending.clone());
                }
                let outcome = if pending.complete() {
                    pending
                } else {
                    collect(
                        &manager,
                        &slot,
                        config,
                        &file_path,
                        &content,
                        &pending.pending_servers,
                        captured_at,
                        deadline,
                    )
                    .unwrap_or(pending)
                };
                // A sequential caller must not mistake the completed collector
                // for an overlapping edit.
                drop(running);
                if Instant::now() < deadline {
                    let _ = tx.try_send(outcome);
                }
            })
        {
            crate::slog_warn!("could not start post-edit diagnostics collector: {err}");
            return selection_pending();
        }
        rx.recv_deadline(deadline).unwrap_or_else(|_| {
            pending_rx
                .try_recv()
                .unwrap_or_else(|_| selection_pending())
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn lsp_post_edit_worker_running_for_test(&self) -> bool {
        self.lsp_post_edit_worker_running.load(Ordering::Acquire)
    }
}

fn prime_patch_files(
    manager: &Arc<parking_lot::Mutex<LspManager>>,
    config: &Config,
    files: &[(PathBuf, String)],
    captured_at: Instant,
    deadline: Instant,
) -> bool {
    let mut targets = Vec::new();
    for (path, content) in files {
        if Instant::now() >= deadline {
            return false;
        }
        let expected = resolve_post_edit_servers(manager, path, config);
        if !expected.complete() {
            // Start any cold servers before sending the batch. Otherwise a
            // server first started during collection misses the initial pass.
            manager::start_servers_for_file_unlocked(|| manager.lock(), path, config);
            targets.push((path, content, expected.pending_servers));
        }
    }
    if targets.is_empty() {
        return true;
    }
    let Some(mut lsp) = manager.try_lock_until(deadline) else {
        return false;
    };
    lsp.drain_events();
    for (path, content, expected) in targets {
        if Instant::now() >= deadline {
            return false;
        }
        let result = lsp.notify_post_edit_versioned(path, content, config, captured_at);
        match result {
            Ok(sent) => {
                if let Some(error) = sent.sync_error {
                    crate::slog_warn!("patch LSP sync failed for {}: {error}", path.display());
                    return false;
                }
                if !sent.superseded.is_empty()
                    || expected
                        .iter()
                        .any(|key| !sent.versions.iter().any(|(sent_key, _)| sent_key == key))
                {
                    return false;
                }
            }
            Err(error) => {
                crate::slog_warn!("patch LSP sync failed for {}: {error}", path.display());
                return false;
            }
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn collect(
    manager: &Arc<parking_lot::Mutex<LspManager>>,
    slot: &PendingLspChangeSlot,
    config: Arc<Config>,
    file_path: &Path,
    content: &str,
    expected: &[ServerKey],
    captured_at: Instant,
    deadline: Instant,
) -> Option<PostEditWaitOutcome> {
    let locked = if Instant::now() < deadline {
        manager::start_servers_for_file_unlocked(|| manager.lock(), file_path, &config);
        manager.try_lock_until(deadline)
    } else {
        None
    };
    if locked.is_none() || Instant::now() >= deadline {
        drop(locked);
        // A newer edit may be on disk when the manager frees up. The backlog
        // reads the current contents rather than sending the captured edit late.
        queue_lsp_change(manager, slot, config, |pending| {
            pending.queue_document(file_path, true)
        });
        return None;
    }
    let mut lsp = locked.expect("manager lock acquired before deadline");

    // Drain queued publishes and capture epochs before sending the edit so
    // late pre-edit diagnostics cannot be mistaken for a fresh result.
    lsp.drain_events();
    let open = lsp.open_document_alias_servers(file_path);
    let expected = if open.is_empty() { expected } else { &open };
    let pre_snapshot = lsp.snapshot_pre_edit_state(file_path);
    let (notification, error) =
        match lsp.notify_post_edit_versioned(file_path, content, &config, captured_at) {
            Ok(mut notification) => {
                let error = notification.sync_error.take();
                (notification, error)
            }
            Err(error) => (Default::default(), Some(error)),
        };
    if let Some(err) = error {
        crate::slog_warn!("sync error for {}: {err}", file_path.display());
    }
    // Startup and sync can fail independently for each producer. Only wait
    // on producers with a target version; keep the others marked as missing.
    let missing: Vec<_> = expected
        .iter()
        .filter(|key| {
            !notification.versions.iter().any(|(sent, _)| sent == *key)
                && !notification.superseded.contains(key)
        })
        .cloned()
        .collect();
    let unresponsive: Vec<_> = missing
        .iter()
        .filter(|key| lsp.producer_failure(key) == Some("server not responding"))
        .cloned()
        .collect();
    drop(lsp);

    if !notification.superseded.is_empty() {
        // The text already sent to these servers may itself have drifted from
        // disk. Refresh from disk instead of replaying this caller's old text.
        queue_lsp_change(manager, slot, Arc::clone(&config), |pending| {
            pending.queue_document(file_path, true)
        });
    }
    if notification.versions.is_empty() {
        return Some(PostEditWaitOutcome {
            pending_servers: missing.into_iter().chain(notification.superseded).collect(),
            unresponsive_servers: unresponsive,
            ..Default::default()
        });
    }

    // A server that pulls diagnostics may not publish at all. The freshness
    // wait rechecks the store after waiting for the pull outside the manager.
    if let Err(err) = manager::pull_file_diagnostics_unlocked(
        || manager.lock(),
        file_path,
        &config,
        Some(deadline.saturating_duration_since(Instant::now())),
    ) {
        crate::slog_warn!(
            "post-edit LSP diagnostic pull failed for {}: {err}",
            file_path.display()
        );
    }
    let mut outcome = crate::lsp::fresh_wait::wait_for_post_edit_notification_unlocked(
        || manager.lock(),
        file_path,
        notification,
        pre_snapshot,
        deadline,
    );
    outcome.pending_servers.extend(missing);
    outcome.unresponsive_servers.extend(unresponsive);
    Some(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UserServerDef;
    use crate::lsp::registry::ServerKind;

    fn assert_failed_start_is_reported(answering_server: bool) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("main.aft-edit-test");
        let marker = "lsp-test-root.toml";
        std::fs::write(dir.path().join(marker), "").unwrap();
        std::fs::write(&file, "edited text").unwrap();
        let server = |id: &str, binary: PathBuf| UserServerDef {
            id: id.into(),
            binary: binary.to_str().unwrap().into(),
            extensions: vec!["aft-edit-test".into()],
            root_markers: vec![marker.into()],
            ..Default::default()
        };
        let mut config = Config::default();
        config
            .lsp_servers
            .push(server("missing", dir.path().join("missing-binary")));
        if answering_server {
            config.lsp_servers.push(server(
                "answering",
                crate::fake_lsp_test_helper::fake_server_binary(),
            ));
        }
        assert_eq!(
            manager::expected_server_keys_for_file(&file, &config).len(),
            1 + usize::from(answering_server)
        );
        let ctx = AppContext::new(Box::new(crate::parser::TreeSitterProvider::new()), config);
        let outcome =
            ctx.lsp_notify_and_collect_diagnostics(&file, "edited text", Duration::from_secs(5));

        assert!(!outcome.complete(), "{outcome:?}");
        assert_eq!(outcome.pending_servers.len(), 1, "{outcome:?}");
        assert_eq!(
            outcome.pending_servers[0].kind,
            ServerKind::Custom("missing".into())
        );
        assert_eq!(
            outcome.diagnostics.len(),
            if answering_server { 2 } else { 0 }
        );
    }

    #[test]
    fn post_edit_diagnostics_names_the_only_failed_start() {
        assert_failed_start_is_reported(false);
    }

    #[test]
    fn post_edit_diagnostics_names_failed_start_and_keeps_fresh_results() {
        assert_failed_start_is_reported(true);
    }
}
