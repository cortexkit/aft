use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DocumentClose<'a> {
    DiscardDiagnostics,
    KeepDiagnostics,
    Deleted,
    /// Another file takes over the document's name in the server.
    ReplacedBy(&'a Path),
}

impl LspManager {
    /// Clear cached diagnostics and retire the LSP document if the file was removed.
    pub fn clear_diagnostics_for_file(&mut self, file: &Path) -> bool {
        self.clear_diagnostics_for_path(file, !file.exists())
    }

    /// Retire the old document even if the watcher finds a replacement at this path.
    pub fn retire_removed_document(&mut self, file: &Path) -> bool {
        self.clear_diagnostics_for_path(file, true)
    }

    fn clear_diagnostics_for_path(&mut self, file: &Path, deleted: bool) -> bool {
        let mut removed = deleted && self.retire_removed_link_documents(file);
        // A replacement symlink at the removed name does not authorize
        // closing the document for its new target.
        if deleted && file.is_symlink() {
            if let Some(entry) = super::document_path::document_entry_path(file) {
                removed |= self.diagnostics.clear_for_file(&entry);
                self.retire_open_or_replaying_path(&entry);
            }
            return removed;
        }
        let mut candidates = diagnostic_path_candidates(file);
        if deleted {
            let resolved = resolve_for_lsp_uri(file);
            if !candidates.contains(&resolved) {
                candidates.push(resolved);
            }
        }
        for path in candidates {
            removed |= self.diagnostics.clear_for_file(&path);
            if deleted {
                self.retire_open_or_replaying_path(&path);
            }
        }
        removed
    }

    /// Retire the document selected by a removed link, or under a link whose
    /// target was removed. Use the removed entry's name, not where it leads now.
    pub(crate) fn retire_removed_link_documents(&mut self, file: &Path) -> bool {
        // A deleted folder brings thousands of these at once, and naming each
        // one asks the disk. Files are seldom open under a link.
        let named_by_link = self.documents.values().any(|store| store.has_aliases())
            || self.starting.values().any(|reservation| {
                reservation
                    .pending_notifications
                    .values()
                    .any(Option::is_some)
            });
        if !named_by_link {
            return false;
        }
        let entry = super::document_path::document_entry_path(file)
            .unwrap_or_else(|| resolve_for_lsp_uri(file));
        let Ok(uri) = uri_for_path(&entry) else {
            return false;
        };
        for reservation in self.starting.values_mut() {
            reservation.pending_notifications.retain(|target, link| {
                !link
                    .as_ref()
                    .is_some_and(|link| link == &entry || target == &entry)
            });
        }
        let owners: Vec<_> = self
            .documents
            .iter()
            .filter_map(|(key, store)| {
                let target = store
                    .canonical_for_alias(&uri)
                    .or_else(|| store.alias_uri(&entry).map(|_| entry.as_path()))?;
                Some((target.to_path_buf(), key.clone()))
            })
            .collect();
        for (target, key) in &owners {
            self.close_removed_path(target, std::slice::from_ref(key));
        }
        !owners.is_empty()
    }

    fn retire_open_or_replaying_path(&mut self, path: &Path) {
        let mut deferred = HashSet::new();
        for (key, reservation) in &mut self.starting {
            if reservation.notification_versions.contains_key(path) {
                reservation.pending_notifications.remove(path);
                if reservation.replay_pid.is_some() {
                    // Any already queued didOpen must precede our didClose.
                    reservation.removed_during_replay.insert(path.to_path_buf());
                    deferred.insert(key.clone());
                }
            }
        }
        let owners = self
            .documents
            .iter()
            .filter_map(|(key, store)| {
                (store.is_open(path) && !deferred.contains(key)).then(|| key.clone())
            })
            .collect::<Vec<_>>();
        self.close_removed_path(path, &owners);
    }

    fn close_removed_path(&mut self, path: &Path, owners: &[ServerKey]) {
        if !owners.is_empty() {
            if let Err(err) = self.close_documents_at_path(path, owners, DocumentClose::Deleted) {
                slog_warn!("could not close deleted document {}: {err}", path.display());
            }
        }
    }

    pub(super) fn finish_notification_replay(
        &mut self,
        key: &ServerKey,
        result: StartupReplayResult,
    ) {
        if self
            .clients
            .get(key)
            .is_none_or(|client| client.child_pid() != result.pid)
        {
            self.fail_notification_replay(key, "server not found".into());
            return;
        }
        self.install_replayed_documents(key, result.documents);
        if !self.clients.contains_key(key) {
            self.fail_notification_replay(key, "server not found".into());
        } else if let Some(error) = result.error {
            self.fail_notification_replay(key, error.to_string());
        } else if self
            .starting
            .get(key)
            .is_some_and(|r| !r.pending_notifications.is_empty())
        {
            self.start_notification_replay(key);
        } else {
            self.complete_startup_outcome(key, None);
        }
    }

    fn fail_notification_replay(&mut self, key: &ServerKey, reason: String) {
        self.complete_startup_outcome(
            key,
            Some(ServerAttemptResult::SpawnFailed {
                binary: self.server_binaries.get(key).cloned().unwrap_or_default(),
                reason,
            }),
        );
    }

    fn install_replayed_documents(
        &mut self,
        key: &ServerKey,
        documents: Vec<StartupReplayDocument>,
    ) {
        let mut retired = self
            .starting
            .get_mut(key)
            .map(|reservation| std::mem::take(&mut reservation.removed_during_replay))
            .unwrap_or_default();
        for document in documents {
            let store = self.documents.entry(key.clone()).or_default();
            store.sync_at_version(document.path.clone(), document.version, &document.disk);
            if let Some(alias) = &document.alias {
                store.remember_alias(&document.path, alias);
                if uri_to_path(alias).as_deref() != Some(&document.path) {
                    // The writer may have sent didOpen while the link or its
                    // target was being removed. Close it after that send.
                    retired.insert(document.path.clone());
                }
            }
            if !retired.contains(&document.path) {
                if let Ok(uri) = self.document_uri(key, &document.path) {
                    if let Some(client) = self.clients.get_mut(key) {
                        client.record_startup_sync(&uri, document.opened, document.saved);
                    }
                }
                self.note_document_sync_for_diagnostics(key, &document.path);
            }
        }
        for path in retired {
            self.close_removed_path(&path, std::slice::from_ref(key));
        }
    }

    /// Close a document only in the specified servers.
    ///
    /// Scoped inspection uses this to release documents it opened without
    /// disturbing pre-existing editor documents in other server stores.
    pub(crate) fn close_file_for_servers(
        &mut self,
        file_path: &Path,
        server_keys: &[ServerKey],
    ) -> Result<(), LspError> {
        let canonical_path = canonicalize_for_lsp(file_path)?;
        self.close_documents_at_path(
            &canonical_path,
            server_keys,
            DocumentClose::DiscardDiagnostics,
        )
    }

    /// Close a document whose name the server is about to get for another file.
    pub(super) fn close_replaced_document(
        &mut self,
        key: &ServerKey,
        canonical_path: &Path,
        replacement: &Path,
    ) -> Result<(), LspError> {
        self.close_documents_at_path(
            canonical_path,
            std::slice::from_ref(key),
            DocumentClose::ReplacedBy(replacement),
        )
    }

    fn close_documents_at_path(
        &mut self,
        canonical_path: &Path,
        server_keys: &[ServerKey],
        mode: DocumentClose<'_>,
    ) -> Result<(), LspError> {
        let mut first_error = None;
        let mut retired = Vec::new();

        for key in server_keys {
            let was_open = self
                .documents
                .get(key)
                .is_some_and(|store| store.is_open(canonical_path));
            if !was_open {
                continue;
            }

            let uri = self.document_uri(key, canonical_path)?;
            let mut close_order = None;
            if let Some(client) = self.clients.get_mut(key) {
                let sent = client.send_notification_ordered::<DidCloseTextDocument>(
                    DidCloseTextDocumentParams {
                        text_document: TextDocumentIdentifier::new(uri.clone()),
                    },
                );
                close_order = sent.as_ref().ok().copied();
                if let Err(err) = sent {
                    let was_queued = matches!(err, LspError::Timeout(_));
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                    if !was_queued {
                        if mode != DocumentClose::Deleted {
                            // Keep the open entry so a later retry sends
                            // didClose rather than a duplicate didOpen.
                            continue;
                        }
                        // Detach the client so a later didOpen cannot duplicate
                        // the document it failed to close.
                        retired.push((key.clone(), self.detach_idle_client(key)));
                    }
                }
                if mode == DocumentClose::KeepDiagnostics {
                    self.note_inspect_closed_document(key, canonical_path);
                }
            }

            if let Some(store) = self.documents.get_mut(key) {
                store.close(canonical_path);
                if mode == DocumentClose::Deleted {
                    store.note_removed_uri(canonical_path, close_order);
                }
                // A late report for the closed document names the replacement,
                // and must not count as an answer about that file.
                if let DocumentClose::ReplacedBy(replacement) = mode {
                    store.note_removed_uri(replacement, close_order);
                }
            }
            if mode != DocumentClose::KeepDiagnostics {
                self.diagnostics.clear_for_server_file(key, canonical_path);
                // Clear earlier scoped-close bookkeeping that would suppress
                // the empty report from this close.
                self.late_close_replies
                    .remove(&(key.clone(), canonical_path.to_path_buf()));
            }
            if mode == DocumentClose::Deleted {
                self.note_document_sync_for_diagnostics(key, canonical_path);
                self.end_inspect_close_exception(canonical_path);
                self.invalidate_diagnostic_content(key, canonical_path);
            }
        }
        Self::spawn_idle_lsp_reap(retired);

        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Close documents a scoped inspect opened with
    /// [`Self::open_document_for_servers`]. The diagnostics collected while
    /// they were open stay in the store: they are the latest analysis of the
    /// file. A later change makes them stale: an AFT edit marks a pulled
    /// report stale when it sends the new text, the watcher marks every
    /// report stale on an external edit inside the project, and the next
    /// scoped inspect re-sends a document that changed on disk (see
    /// [`Self::resync_drifted_document`]). The server's reply to the close is
    /// ignored (see `inspect_closed_documents`).
    pub(crate) fn close_inspect_documents(
        &mut self,
        file_path: &Path,
        server_keys: &[ServerKey],
    ) -> Result<(), LspError> {
        let canonical_path = canonicalize_for_lsp(file_path)?;
        self.close_documents_at_path(&canonical_path, server_keys, DocumentClose::KeepDiagnostics)
    }

    /// Close the documents a file pull opened only to ask about them (see
    /// [`PullFileResult::opened_for_pull`]), keeping the diagnostics they
    /// produced, as a scoped inspect does with
    /// [`Self::close_inspect_documents`]. A document AFT edits stays open:
    /// an edit opens it through `didOpen`/`didChange`, not through a pull.
    /// A document reopened or edited since the pull is left open.
    pub fn close_documents_opened_for_pulls(
        &mut self,
        file_path: &Path,
        results: &[PullFileResult],
    ) {
        let Ok(canonical) = canonicalize_for_lsp(file_path) else {
            return;
        };
        let keys: Vec<ServerKey> = results
            .iter()
            .filter_map(|result| {
                let (instance, version) = result.opened_for_pull?;
                let key = &result.server_key;
                let same_instance = self.clients.get(key)?.instance == instance;
                let same_version = self.documents.get(key)?.version(&canonical) == Some(version);
                (same_instance && same_version).then(|| key.clone())
            })
            .collect();
        if keys.is_empty() {
            return;
        }
        if let Err(error) = self.close_inspect_documents(file_path, &keys) {
            crate::slog_warn!(
                "closing {} after a diagnostics pull failed: {error}",
                file_path.display()
            );
        }
    }
}
