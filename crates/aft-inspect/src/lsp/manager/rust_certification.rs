//! Apply certified rust-analyzer checks to the manager's diagnostics.
//!
//! The drain only hands an ended check to its certification worker (see
//! `completed_rust_check::certifier`); the capture runs without the manager
//! lock. The worker's result is applied here, under the lock, either by the
//! next drain or by the worker itself through the manager's owner.

use super::*;
use crate::lsp::completed_rust_check::certifier::Notify;
#[cfg(feature = "test-hooks")]
use crate::lsp::completed_rust_check::trace;
use crate::lsp::completed_rust_check::SavedCheck;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct WarmingRustCheckInputStamp {
    instance: crate::lsp::client::ServerInstanceId,
    input_generation: u64,
    check_generation: u64,
}

impl LspManager {
    /// Marks the inputs seen by a still-indexing server whose own saved check
    /// can answer. A different client or a delivered edit invalidates the mark.
    pub(crate) fn warming_rust_check_input_stamp(
        &self,
        key: &ServerKey,
    ) -> Option<WarmingRustCheckInputStamp> {
        if self.rust_cargo_disabled_for_worker()
            || !self.saved_rust_check_applies(key)
            || !self.server_is_warming(key)
            || self.inspect_rust_checks.contains_key(key)
            || self.pending_watched_changes.contains_key(key)
        {
            return None;
        }
        let client = self.clients.get(key)?;
        Some(WarmingRustCheckInputStamp {
            instance: client.instance,
            input_generation: client.diagnostic_input_generation(),
            check_generation: client.completed_rust_check.as_ref()?.saved_generation()?,
        })
    }

    #[cfg(test)]
    pub(crate) fn install_completed_rust_check_for_test(
        &mut self,
        key: &ServerKey,
        check: crate::lsp::completed_rust_check::CompletedRustCheck,
    ) {
        self.clients.get_mut(key).unwrap().completed_rust_check = Some(check);
    }

    /// Saved completed checks that still match the Rust inputs as they are
    /// now, for servers whose live check cannot answer. Validating a record
    /// fingerprints the inputs, which can take seconds, so the manager lock
    /// is released while the probes run and the servers are looked up again
    /// once it is taken back: a record is used only if its server, its state
    /// and the record itself are unchanged.
    pub fn saved_rust_checks_unlocked(
        manager: &parking_lot::Mutex<LspManager>,
        deadline: Instant,
    ) -> HashMap<ServerKey, SavedCheck> {
        let (validations, inspect_checks) = {
            let lsp = manager.lock();
            if lsp.rust_cargo_disabled_for_worker() {
                return HashMap::new();
            }
            let validations = lsp
                .clients
                .iter()
                .filter_map(|(key, client)| {
                    let applies = lsp.saved_rust_check_applies(key);
                    #[cfg(feature = "test-hooks")]
                    if key.kind == ServerKind::Rust {
                        trace::record(
                            &key.root,
                            format_args!(
                                "saved check candidate: eligible={applies}, live failure={}, live check current={}, generation={:?}, budget left={:?}",
                                lsp.producer_failure(key).is_some(),
                                lsp.rust_check_completed_current(key),
                                client
                                    .completed_rust_check
                                    .as_ref()
                                    .and_then(|check| check.saved_generation()),
                                deadline.saturating_duration_since(Instant::now())
                            ),
                        );
                    }
                    if !applies {
                        return None;
                    }
                    let validation = client
                        .completed_rust_check
                        .as_ref()?
                        .start_validation(deadline)?;
                    Some((key.clone(), client.instance, validation))
                })
                .collect::<Vec<_>>();
            let inspect_checks = lsp
                .inspect_rust_checks
                .iter()
                .map(|(key, check)| (key.clone(), Arc::clone(check)))
                .collect::<Vec<_>>();
            (validations, inspect_checks)
        };
        let validated = validations
            .into_iter()
            .filter_map(|(key, instance, validation)| {
                let record = validation.wait();
                #[cfg(feature = "test-hooks")]
                trace::record(
                    &key.root,
                    format_args!(
                        "saved check caller: received={}, in budget={}",
                        record.is_some(),
                        Instant::now() < deadline,
                    ),
                );
                Some((key, instance, validation, record?))
            })
            .collect::<Vec<_>>();
        // An inspect-owned check is locked while its Cargo run is in progress;
        // that request reports the check itself.
        let inspected = inspect_checks
            .into_iter()
            .filter_map(|(key, check)| {
                let record = check.try_lock()?.validated(deadline)?;
                Some((key, check, record))
            })
            .collect::<Vec<_>>();
        let lsp = manager.lock();
        let mut saved = HashMap::new();
        if lsp.rust_cargo_disabled_for_worker() {
            return saved;
        }
        for (key, instance, validation, record) in validated {
            let unchanged = lsp.clients.get(&key).is_some_and(|client| {
                client.instance == instance
                    && client
                        .completed_rust_check
                        .as_ref()
                        .is_some_and(|cache| validation.still_saved_in(cache))
            });
            let accepted = unchanged && lsp.saved_rust_check_applies(&key);
            #[cfg(feature = "test-hooks")]
            trace::record(
                &key.root,
                format_args!("saved check manager: unchanged={unchanged}, accepted={accepted}"),
            );
            if accepted {
                saved.insert(key, record);
            }
        }
        for (key, check, record) in inspected {
            if lsp
                .inspect_rust_checks
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, &check))
            {
                saved.insert(key, record);
            }
        }
        saved
    }

    /// Whether a saved record may stand in for this server's live check: a
    /// Rust server that has not failed and whose live check is not current.
    fn saved_rust_check_applies(&self, key: &ServerKey) -> bool {
        key.kind == ServerKind::Rust
            && self.producer_failure(key).is_none()
            && !self.rust_check_completed_current(key)
    }

    /// What a certification worker runs once its capture finished: apply the
    /// result under the manager lock without waiting for another server event.
    /// A manager nobody shares has no owner; its next drain applies the result.
    pub(super) fn rust_certification_notify(&self) -> Option<Notify> {
        let owner = self.startup_owner.clone();
        if owner.strong_count() == 0 {
            return None;
        }
        Some(Arc::new(move || {
            if let Some(manager) = owner.upgrade() {
                manager.lock().apply_rust_certifications_from_worker();
            }
        }))
    }

    /// Take every certification a worker finished for a check that is still
    /// current, saving each record as the check's latest completed result.
    pub(super) fn take_rust_certifications(&mut self) -> Vec<(ServerKey, SavedCheck)> {
        self.clients
            .iter_mut()
            .filter_map(|(key, client)| {
                let check = client.completed_rust_check.as_mut()?.take_certified()?;
                Some((key.clone(), check))
            })
            .collect()
    }

    /// Whether this server's ended check is waiting for its certification
    /// worker. Its compiler rows may still be proven by that certification.
    pub(crate) fn rust_certification_pending(&self, key: &ServerKey) -> bool {
        self.clients
            .get(key)
            .and_then(|client| client.completed_rust_check.as_ref())
            .is_some_and(|cache| cache.certification_pending())
    }

    /// The earliest moment a pending certification counts as refused.
    pub(super) fn rust_certification_deadline(&self) -> Option<Instant> {
        self.clients
            .values()
            .filter_map(|client| {
                client
                    .completed_rust_check
                    .as_ref()?
                    .certification_deadline()
            })
            .min()
    }

    /// Whether a worker finished a certification that no drain applied yet.
    pub(super) fn rust_certification_ready(&self) -> bool {
        self.clients.values().any(|client| {
            client
                .completed_rust_check
                .as_ref()
                .is_some_and(|cache| cache.certification_ready())
        })
    }

    /// Store each certified check's compiler rows for the files whose content
    /// it proves. Returns whether any diagnostics changed.
    pub(super) fn apply_completed_rust_checks(
        &mut self,
        completed_checks: Vec<(ServerKey, SavedCheck)>,
        accepted_snapshots: &mut Vec<AcceptedDiagnosticSnapshot>,
    ) -> bool {
        let mut diagnostics_changed = false;
        for (key, check) in completed_checks {
            for (file, compiler) in &check.diagnostics {
                let Some(hash) = check.content_hash(file) else {
                    continue;
                };
                let document = self.documents.get(&key).and_then(|store| store.entry(file));
                if document.is_some_and(|document| document.content_hash != Some(hash)) {
                    continue;
                }
                // A bounded inspect can close and reopen a document before a
                // delayed compiler push arrives. Its old or absent version is
                // not document authority, but the completed check's verified
                // inputs prove which bytes its compiler diagnostics describe.
                self.diagnostics
                    .latest_push_for_pull_servers
                    .insert((key.clone(), file.clone()), compiler.clone());
                // The completed check's verified inputs match these rows to
                // the file's content.
                self.unproven_rust_compiler_reports
                    .remove(&(key.clone(), file.clone()));
                let pulled = self
                    .diagnostics
                    .latest_pull_for_rust
                    .get(&(key.clone(), file.clone()));
                let has_pull = pulled.is_some();
                let merged =
                    union_of_diagnostics(pulled.cloned().unwrap_or_default(), compiler.clone());
                let version = document.map(|document| document.version);
                self.diagnostics.publish_full_with_provisional(
                    key.clone(),
                    file.clone(),
                    merged,
                    None,
                    version,
                    false,
                );
                self.diagnostics.certify_content(&key, file, Some(hash));
                if has_pull {
                    self.diagnostics.mark_document_pull(&key, file);
                }
                diagnostics_changed = true;
                if let Some(snapshot) = self.accepted_snapshot_for_file(&key, file) {
                    accepted_snapshots.push(snapshot);
                }
            }
        }
        diagnostics_changed
    }

    /// Apply finished certifications outside a drain. Their snapshots wait
    /// for the next drain to deliver them, and callers waiting with the lock
    /// released are woken to look again.
    fn apply_rust_certifications_from_worker(&mut self) {
        let checks = self.take_rust_certifications();
        let mut snapshots = Vec::new();
        self.apply_completed_rust_checks(checks, &mut snapshots);
        self.pending_diagnostic_observations.extend(snapshots);
        // A refused certification changes the check's state too.
        self.wake_post_edit_waiters();
    }
}
