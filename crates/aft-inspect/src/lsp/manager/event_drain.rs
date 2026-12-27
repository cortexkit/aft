use super::*;
use crate::lsp::analysis_progress::{Transition, ANALYSIS_TOKEN_LIMIT};
#[cfg(feature = "test-hooks")]
use crate::lsp::completed_rust_check::trace;
use crate::lsp::event_ingress::{IngressOverflow, ScopedReportLease};

#[path = "rust_certification.rs"]
mod rust_certification;
#[cfg(all(test, unix))]
#[path = "rust_certification_tests.rs"]
mod rust_certification_tests;
#[cfg(test)]
#[path = "rust_saved_check_restart_tests.rs"]
mod rust_saved_check_restart_tests;

fn earliest_settle(current: Option<Instant>, candidate: Option<Instant>) -> Option<Instant> {
    current.into_iter().chain(candidate).min()
}

impl LspManager {
    /// The most recent server-exit log lines, oldest first.
    #[doc(hidden)]
    pub fn recent_server_exit_log_lines(&self) -> Vec<String> {
        self.recent_exit_log_lines.iter().cloned().collect()
    }

    pub(super) fn record_exit_log_line(&mut self, line: String) {
        if self.recent_exit_log_lines.len() == RECENT_EXIT_LOG_LINES {
            self.recent_exit_log_lines.pop_front();
        }
        self.recent_exit_log_lines.push_back(line);
    }

    /// Keep a stopped server's report until its exit event is drained.
    pub(super) fn remember_exit_report(
        &mut self,
        instance: ServerInstanceId,
        report: ServerExitReport,
    ) {
        if self.pending_exit_reports.len() >= PENDING_EXIT_REPORTS_CAP {
            // Each report is consumed by its server's exit event. If the
            // buffer fills before then, log directly rather than growing it.
            report.log_exit("exit_event_pending", "exit event not yet seen");
            self.record_exit_log_line(report.log_line("exit event not yet seen"));
            return;
        }
        self.pending_exit_reports
            .insert((instance, report.pid), report);
    }

    /// Retiring a server's stdout reader must not lose its saved failure details. Removing only
    /// its instance/PID pair also protects a replacement's report if the OS has
    /// reused the PID; this cleanup never changes live clients or diagnostics.
    pub(super) fn consume_pending_exit_report(&mut self, receipt: &ReceivedLspEvent) -> bool {
        let LspEvent::ServerExited { pid, reason, .. } = &receipt.event else {
            return false;
        };
        let Some(instance) = receipt.instance else {
            return false;
        };
        let Some(report) = self.pending_exit_reports.remove(&(instance, *pid)) else {
            return false;
        };
        let detail = reason.to_string();
        report.log_exit(reason.code(), &detail);
        self.record_exit_log_line(report.log_line(&detail));
        true
    }

    pub(crate) fn scoped_report_lease(&self) -> ScopedReportLease {
        self.event_tx.scoped_report_lease()
    }

    pub(crate) fn reserve_scoped_reports_for_file(
        &self,
        lease: &mut ScopedReportLease,
        file: &Path,
        keys: &[ServerKey],
        file_cap: usize,
    ) {
        let Ok(path) = canonicalize_for_lsp(file) else {
            return;
        };
        lease.reserve(
            keys.iter().filter_map(|key| {
                let client = self.clients.get(key)?;
                let uri = self.document_uri(key, &path).ok()?;
                Some((client.instance, uri.as_str().to_owned()))
            }),
            file_cap,
        );
    }

    /// Drain all pending LSP events. Call from the main loop.
    pub fn drain_events(&mut self) -> DrainedLspEvents {
        self.drain_events_bounded(usize::MAX)
    }

    /// Whether the maintenance scheduler should run an LSP drain.
    pub fn has_pending_events(&self) -> bool {
        !self.event_rx.is_empty()
            || self
                .rust_publish_settle_at
                .is_some_and(|deadline| deadline <= self.retry_clock.now())
            || self
                .versionless_push_settle_at
                .is_some_and(|deadline| deadline <= Instant::now())
            || self.event_tx.pending(|key, id| self.ingress_ready(key, id))
            || self
                .clients
                .values()
                .any(|client| client.watched_stale() && !client.has_pending_requests())
            || !self.pending_diagnostic_observations.is_empty()
            || self.rust_certification_ready()
            || !self.ready_startup_events.is_empty()
            || (!self.is_quiesced()
                && self.pending_watched_changes.keys().any(|key| {
                    !self.starting.contains_key(key)
                        && self
                            .clients
                            .get(key)
                            .is_some_and(LspClient::has_watched_file_registration)
                }))
    }

    pub fn drain_events_bounded(&mut self, max_events: usize) -> DrainedLspEvents {
        self.drain_events_inner(max_events, false)
    }

    pub(super) fn drain_events_inner(
        &mut self,
        max_events: usize,
        preserve_pull_observations: bool,
    ) -> DrainedLspEvents {
        let max_events = max_events.min(EVENT_CAP * 2);
        let _ = self.ingress_rx.try_recv();
        let now = Instant::now();
        for cache in self.watched_lifecycle.values_mut() {
            cache.expire(now);
        }
        let mut overflowed = self.apply_ingress_overflows();
        self.publish_completed_starts();
        let mut events = Vec::new();
        let mut instances = Vec::new();
        let mut processed = 0;
        let mut deferred_pull_events = Vec::new();
        let mut accepted_snapshots = if preserve_pull_observations {
            Vec::new()
        } else {
            std::mem::take(&mut self.pending_diagnostic_observations)
        };
        let mut diagnostics_changed = !accepted_snapshots.is_empty();
        while processed < max_events {
            if !preserve_pull_observations {
                if let Some(delivery) = self.ready_startup_events.pop_front() {
                    processed += 1;
                    if self.event_tx.predates_overflow(&delivery.event)
                        || self.watched_stale_event(&delivery.event)
                    {
                        continue;
                    }
                    diagnostics_changed |= delivery.published.is_some();
                    if let Some(ref published) = delivery.published {
                        if self.startup_publish_is_current(published) {
                            if let Some(snapshot) =
                                self.accepted_snapshot_for_file(&published.key, &published.file)
                            {
                                accepted_snapshots.push(snapshot);
                            }
                        }
                    }
                    instances.push(delivery.event.instance);
                    events.push(delivery.event.event);
                    continue;
                }
            }
            let Some(event) = self
                .event_tx
                .take_exit()
                .or_else(|| self.event_rx.try_recv().ok())
            else {
                break;
            };
            processed += 1;
            if self.event_tx.overflow_pending_for(&event) {
                overflowed.extend(self.apply_ingress_overflows());
            }
            if preserve_pull_observations
                && matches!(event.event, LspEvent::DocumentDiagnosticsPulled { .. })
            {
                if self.accept_event_instance(&event.event, event.instance) {
                    deferred_pull_events.push(event);
                }
                continue;
            }
            if !self.admit_event(&event) {
                continue;
            }
            if self.defer_startup_event(&event) {
                continue;
            }
            // `handle_ready_event` returns the file of a stored publish; the
            // snapshot reuses it instead of parsing the payload again.
            if let Some(file) = self.handle_ready_event(&event) {
                diagnostics_changed = true;
                if let Some(snapshot) = self.accepted_live_publish_snapshot(&event.event, &file) {
                    accepted_snapshots.push(snapshot);
                }
            }
            instances.push(event.instance);
            events.push(event.event);
        }
        for event in deferred_pull_events {
            let _ = self.event_tx.send(event);
        }
        let has_more = processed >= max_events
            && (!self.event_rx.is_empty()
                || self.event_tx.pending(|key, id| self.ingress_ready(key, id))
                || (!preserve_pull_observations && !self.ready_startup_events.is_empty()));
        self.send_due_rust_saves();
        let mut promoted_reports = Vec::new();
        for (key, client) in &mut self.clients {
            if client.uses_analysis_progress() {
                // Keep previously certified reports as warm snapshots. A fresh
                // inspection still waits for this server to finish analysing
                // because a change can affect dependent files as well.
                let mut no_run = false;
                let promoted = self.diagnostics.promote_provisional_reports(
                    key,
                    |file, epoch, published_at| {
                        let certified =
                            client.analysis_progress_certifies(file, epoch, published_at);
                        no_run |= certified && !client.analysis_progress_covered_by_end(epoch);
                        certified
                    },
                );
                if !promoted.is_empty() {
                    diagnostics_changed = true;
                    if self.diagnostics.has_authoritative_report_for_server(key) {
                        client.note_certified_diagnostics(no_run);
                    }
                }
                promoted_reports.extend(promoted.into_iter().map(|file| (key.clone(), file)));
            }
        }
        // A provisional publication was deliberately absent from live alert
        // ingestion. Deliver its version-checked snapshot once it is certified.
        for (key, file) in promoted_reports {
            if let Some(snapshot) = self.accepted_snapshot_for_file(&key, &file) {
                accepted_snapshots.push(snapshot);
            }
        }
        let certification_notify = self.rust_certification_notify();
        let now = self.retry_clock.now();
        #[cfg(feature = "test-hooks")]
        let was_scheduled = self.rust_publish_settle_at;
        // Only future deadlines can need another timer-driven drain. A due
        // check that still lacks authority needs a new server event instead.
        self.rust_publish_settle_at = None;
        for (key, client) in &mut self.clients {
            // Only the trace below names the server.
            #[cfg(not(feature = "test-hooks"))]
            let _ = key;
            client.advance_rust_check_barrier(now);
            self.rust_publish_settle_at = earliest_settle(
                self.rust_publish_settle_at,
                client.rust_check_barrier_deadline(),
            );
            let Some(deadline) = client.rust_publish_settle_deadline() else {
                continue;
            };
            if deadline > now {
                self.rust_publish_settle_at =
                    earliest_settle(self.rust_publish_settle_at, Some(deadline));
                continue;
            }
            #[cfg(feature = "test-hooks")]
            if was_scheduled.is_some() {
                trace::record(
                    &key.root,
                    format_args!(
                        "settle: current={} provisional={} check_state={:?}",
                        client.rust_check_completed_current(now, FLYCHECK_PUBLISH_SETTLE),
                        client.diagnostics_are_provisional(),
                        client.rust_check_state(now, FLYCHECK_PUBLISH_SETTLE),
                    ),
                );
            }
            if client.rust_check_completed_current(now, FLYCHECK_PUBLISH_SETTLE)
                && !client.diagnostics_are_provisional()
            {
                // Fingerprinting the inputs can take seconds on a large
                // workspace: it runs on the check's certification worker, and
                // a later drain or the worker applies the result.
                if let Some(cache) = client.completed_rust_check.as_mut() {
                    cache.request_certification(certification_notify.clone());
                }
            }
        }
        let completed_checks = self.take_rust_certifications();
        diagnostics_changed |=
            self.apply_completed_rust_checks(completed_checks, &mut accepted_snapshots);
        // A drain must run when a pending certification times out, even if
        // no server event arrives.
        self.rust_publish_settle_at = earliest_settle(
            self.rust_publish_settle_at,
            self.rust_certification_deadline(),
        );
        overflowed.extend(self.apply_ingress_overflows());
        if !overflowed.is_empty() {
            diagnostics_changed = true;
            accepted_snapshots.retain(|snapshot| !overflowed.contains(&snapshot.server_key));
        }
        let now = Instant::now();
        if !has_more
            && self
                .versionless_push_settle_at
                .is_some_and(|deadline| deadline <= now)
        {
            let (settled, next) = self.diagnostics.settled_push_reports(now);
            self.versionless_push_settle_at = next;
            diagnostics_changed |= !settled.is_empty();
            for (key, file) in settled {
                if let Some(snapshot) = self.accepted_snapshot_for_file(&key, &file) {
                    accepted_snapshots.push(snapshot);
                }
            }
        }
        DrainedLspEvents {
            events,
            instances,
            processed,
            diagnostics_changed,
            accepted_snapshots,
            has_more,
        }
    }

    fn ingress_ready(&self, key: &ServerKey, id: ServerInstanceId) -> bool {
        self.clients.get(key).is_some_and(|client| {
            client.instance == id
                && (!(client.uses_analysis_progress() || key.kind == ServerKind::Rust)
                    || !self.starting.contains_key(key))
        })
    }

    /// The next moment a rust-analyzer check can change without a new event,
    /// such as a deferred save falling due or the publish-settle window closing.
    pub fn rust_check_next_timed_change(&self, server_key: &ServerKey) -> Option<Instant> {
        self.clients.get(server_key).and_then(|client| {
            client.rust_check_next_timed_change(Instant::now(), FLYCHECK_PUBLISH_SETTLE)
        })
    }

    pub(super) fn handle_analysis_progress(&mut self, receipt: &ReceivedLspEvent) {
        let Some((token, transition)) = Transition::from_event(&receipt.event) else {
            return;
        };
        let (LspEvent::Notification {
            server_kind, root, ..
        }
        | LspEvent::ServerRequest {
            server_kind, root, ..
        }) = &receipt.event
        else {
            return;
        };
        let key = ServerKey {
            kind: server_kind.clone(),
            root: root.clone(),
        };
        if key.kind == ServerKind::SourceKit {
            if let Some((client, order)) = self.clients.get_mut(&key).zip(receipt.receive_order) {
                if client.sourcekit_index.record(token, transition, order) {
                    // Reports (and their incremental result IDs) obtained
                    // during indexing must not carry over to the next sweep.
                    // Advance the epoch as well so an in-flight reply cannot
                    // restore the reports after they have been discarded.
                    client.watched_epoch = client.watched_epoch.wrapping_add(1);
                    self.invalidate_server_diagnostics(&key);
                }
            }
            return;
        }
        if let Some(client) = self
            .clients
            .get_mut(&key)
            .filter(|client| client.uses_analysis_progress())
        {
            client.record_analysis_progress(
                token,
                transition,
                receipt.receive_order,
                self.diagnostics.current_epoch(),
            );
        }
    }

    pub(crate) fn sourcekit_index_certificate(
        &self,
        key: &ServerKey,
    ) -> Option<(ServerInstanceId, Option<u64>)> {
        self.clients
            .get(key)
            .map(|client| (client.instance, client.sourcekit_index.certificate()))
    }

    pub(super) fn handle_rust_status(&mut self, receipt: &ReceivedLspEvent) {
        if let LspEvent::Notification {
            server_kind: ServerKind::Rust,
            root,
            params: Some(params),
            ..
        } = &receipt.event
        {
            self.event_tx.consume_rust_status(receipt);
            self.handle_server_status(ServerKind::Rust, root.clone(), params);
        }
    }

    pub(super) fn handle_rust_progress(
        &mut self,
        root: PathBuf,
        params: &serde_json::Value,
        order: Option<u64>,
    ) {
        let token = match params.get("token") {
            Some(serde_json::Value::String(token)) => token.clone(),
            Some(serde_json::Value::Number(token)) => token.to_string(),
            _ => return,
        };
        let Some(value) = params.get("value") else {
            return;
        };
        let kind = value
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let title = value.get("title").and_then(serde_json::Value::as_str);
        let key = ServerKey {
            kind: ServerKind::Rust,
            root,
        };
        if let Some(client) = self.clients.get_mut(&key) {
            if matches!(kind, "begin" | "end") {
                slog_info!(
                    "lsp_protocol server=rust root={} method=$/progress event={} token={} title={}",
                    key.root.display(),
                    kind,
                    token,
                    title.unwrap_or("-")
                );
            }
            let message = value.get("message").and_then(serde_json::Value::as_str);
            let matched_end =
                client.record_rust_progress_with_message(&token, kind, title, order, message);
            #[cfg(feature = "test-hooks")]
            if matches!(kind, "begin" | "end") {
                if matched_end && token.starts_with("rust-analyzer/flycheck/") {
                    trace::matched_flycheck_end(&key.root);
                }
                trace::record(
                    &key.root,
                    format_args!(
                        "manager progress {kind} token={token} order={order:?} matched_end={matched_end} message={message:?}",
                    ),
                );
            }
            if !matched_end {
                return;
            }
            // A synchronous waiter can handle END outside the main drain.
            self.rust_publish_settle_at = earliest_settle(
                self.rust_publish_settle_at,
                client.rust_check_barrier_deadline(),
            );
        }
    }

    pub(super) fn handle_rust_check_barrier(
        &mut self,
        key: &ServerKey,
        id: &crate::lsp::jsonrpc::RequestId,
        success: bool,
        received_at: Instant,
    ) {
        if let Some(client) = self.clients.get_mut(key) {
            client.finish_rust_check_barrier(id, success, received_at);
            self.rust_publish_settle_at = earliest_settle(
                self.rust_publish_settle_at,
                client.rust_publish_settle_deadline(),
            );
        }
    }

    pub(super) fn apply_ingress_overflows(&mut self) -> Vec<ServerKey> {
        let overflows = self
            .event_tx
            .take_overflows(|key, id| self.ingress_ready(key, id));
        let mut affected = Vec::new();
        let mut retired = Vec::new();
        for (key, overflow) in overflows {
            match overflow {
                IngressOverflow::Dropped {
                    through,
                    progress,
                    rust_status,
                } => {
                    let client = self.clients.get_mut(&key).unwrap();
                    if key.kind == ServerKind::SourceKit {
                        // The dropped events may include an indexing completion.
                        client.watched_epoch = client.watched_epoch.wrapping_add(1);
                        if let Some(progress) = progress {
                            client.sourcekit_index.recover(progress);
                        }
                    } else if let Some(progress) = progress {
                        client
                            .recover_analysis_progress(progress, self.diagnostics.current_epoch());
                    } else if key.kind == ServerKind::Rust {
                        client.lose_flycheck_progress(through);
                    }
                    tracing::warn!(
                        server = ?key.kind, path = %key.root.display(), reason = "queue_overflow",
                        "language server events were discarded"
                    );
                    self.invalidate_server_diagnostics(&key);
                    if let Some(store) = self.documents.get_mut(&key) {
                        let client = &self.clients[&key];
                        // Wait for a diagnostics request before asking push-only
                        // servers to analyze open text again.
                        store.mark_for_analysis_resync(|file| {
                            !client.uses_document_pull(Some(file))
                        });
                    }
                    if let Some(status) = rust_status {
                        self.handle_rust_status(&status);
                    }
                    // The dropped events may include a server's request to
                    // refresh diagnostics, or a newly registered diagnostics
                    // provider. The reader already recorded which providers
                    // the server offers, but the nudge to pull again may be
                    // gone, and the diagnostics were just invalidated. So
                    // queue pull recovery for the clients that support it.
                    self.queue_open_document_pulls(&key);
                }
                IngressOverflow::ProgressLimit => {
                    tracing::warn!(
                        server = ?key.kind, path = %key.root.display(), limit_count = ANALYSIS_TOKEN_LIMIT,
                        reason = "progress_token_limit", "language server exceeded the limit for unfinished analysis and will be stopped"
                    );
                    retired.push((key.clone(), self.detach_idle_client(&key)));
                }
            }
            affected.push(key);
        }
        if !affected.is_empty() {
            self.wake_post_edit_waiters();
        }
        Self::spawn_idle_lsp_reap(retired);
        affected
    }

    pub(super) fn invalidate_server_diagnostics(&mut self, key: &ServerKey) {
        self.diagnostics.clear_for_server(key);
        self.pending_diagnostic_observations
            .retain(|snapshot| &snapshot.server_key != key);
        self.diagnostics
            .latest_push_for_pull_servers
            .retain(|(server, _), _| server != key);
        self.diagnostics
            .latest_pull_for_rust
            .retain(|(server, _), _| server != key);
        self.unproven_rust_compiler_reports
            .retain(|(server, _), _| server != key);
        if let Some(cache) = self
            .clients
            .get_mut(key)
            .and_then(|client| client.completed_rust_check.as_mut())
        {
            // The missing events can invalidate a check, not the ability to
            // certify and save another one from this analyzer instance.
            cache.invalidate_unproven();
        }
    }
}
