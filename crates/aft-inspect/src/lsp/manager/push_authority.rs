use super::*;

const VERSIONLESS_PUSH_SETTLE: Duration = Duration::from_millis(300);

impl LspManager {
    /// Limit a per-file verdict to the language servers being collected now.
    pub(crate) fn has_authoritative_report_for_file_matching(
        &self,
        file: &Path,
        accepts: impl Fn(&ServerKey) -> bool,
    ) -> bool {
        let normalized = normalize_lookup_path(file);
        self.diagnostics
            .entries_for_file(&normalized)
            .into_iter()
            .any(|(key, entry)| {
                accepts(key)
                    && !entry.stale
                    && !entry.provisional
                    && self.report_matches_current_content(key, &normalized, entry)
                    && self.clients.get(key).is_none_or(|client| {
                        !client.uses_analysis_progress()
                            || ((if client.uses_document_pull(Some(&normalized)) {
                                entry.from_document_pull
                            } else {
                                !self.server_is_warming(key)
                            }) && self
                                .documents
                                .get(key)
                                .and_then(|documents| documents.version(&normalized))
                                .is_none_or(|version| {
                                    entry.version.is_none_or(|reported| reported == version)
                                }))
                    })
            })
    }

    pub(super) fn report_matches_current_content(
        &self,
        key: &ServerKey,
        file: &Path,
        entry: &DiagnosticEntry,
    ) -> bool {
        !entry.pull_recertification_required && self.report_describes_current_text(key, file, entry)
    }

    fn report_describes_current_text(
        &self,
        key: &ServerKey,
        file: &Path,
        entry: &DiagnosticEntry,
    ) -> bool {
        !entry.stale
            && entry.push_settled_by(Instant::now())
            && (!entry.from_receive_order || !self.server_supports_pull_for_file(key, file))
            && entry.content_hash.is_some()
            && entry.content_hash == self.diagnostics.verified_content_hash(file)
            && self
                .documents
                .get(key)
                .and_then(|store| store.version(file))
                .is_none_or(|version| entry.version == Some(version))
    }

    pub(super) fn track_reopened_document(&self, key: &ServerKey, file: &Path) {
        if let Some((client, (order, response))) = self.clients.get(key).zip(
            self.documents
                .get(key)
                .and_then(|store| store.reopen_barrier(file)),
        ) {
            client.track_reopen_barrier(order, response);
        }
    }

    pub(crate) fn ensure_document_reopen_barrier(&self, key: &ServerKey, file: &Path) {
        // A versionless push cannot certify a file served by document pull.
        if self.server_supports_pull_for_file(key, file) {
            return;
        }
        if let Some((client, (order, response))) = self.clients.get(key).zip(
            self.documents
                .get(key)
                .and_then(|store| store.reopen_barrier(file)),
        ) {
            client.ensure_reopen_barrier(order, response);
        }
    }

    pub(super) fn note_document_sync_for_diagnostics(&self, key: &ServerKey, file: &Path) {
        self.track_reopened_document(key, file);
        self.ensure_document_reopen_barrier(key, file);
    }

    pub(super) fn merge_push_with_native_pull(
        &self,
        key: &ServerKey,
        file: &Path,
        pushed: Vec<StoredDiagnostic>,
    ) -> (Vec<StoredDiagnostic>, bool) {
        // A rust-analyzer push in pull mode carries only compiler results.
        // Keep the native diagnostics obtained by a pull for the same text.
        match self
            .diagnostics
            .latest_pull_for_rust
            .get(&(key.clone(), file.to_path_buf()))
        {
            Some(pulled) => (union_of_diagnostics(pulled.clone(), pushed), true),
            None => (pushed, false),
        }
    }

    pub(super) fn receive_diagnostic_push(
        &mut self,
        key: &ServerKey,
        file: &Path,
        published: lsp_types::PublishDiagnosticsParams,
        order: Option<u64>,
    ) -> Option<(Vec<StoredDiagnostic>, bool)> {
        let older_receipt = self
            .documents
            .get(key)
            .is_some_and(|store| store.diagnostic_receipt_is_older(file, order))
            || order
                .zip(
                    self.diagnostics
                        .report_for_server_file(key, file)
                        .and_then(|entry| entry.last_receive_order),
                )
                .is_some_and(|(received, accepted)| received <= accepted);
        if older_receipt {
            return None;
        }
        let versionless = published.version.is_none();
        let check_failed = has_pyright_checker_failure(&key.kind, &published.diagnostics);
        let rows = if check_failed {
            Vec::new()
        } else {
            from_lsp_diagnostics(file.to_path_buf(), published.diagnostics, &key.kind)
        };
        self.record_compiler_push(key, file, &rows, order);
        if versionless
            && self
                .documents
                .get_mut(key)
                .is_some_and(|store| store.rejects_push_after_removal(file, order))
        {
            return None;
        }
        Some((rows, check_failed))
    }

    pub(crate) fn failed_diagnostic_producer(
        &self,
        file: &Path,
        accepts: impl Fn(&ServerKey) -> bool,
    ) -> Option<ServerKey> {
        let file = normalize_lookup_path(file);
        self.diagnostics
            .entries_for_file(&file)
            .into_iter()
            .find_map(|(key, entry)| (entry.check_failed && accepts(key)).then(|| key.clone()))
    }

    /// True when this publish is the late reply to a scoped inspect's
    /// `didClose` for a document AFT has since reopened (see
    /// `late_close_replies`), and must not be stored. A versioned publish
    /// describes the reopened document, so the reply is no longer expected:
    /// the server sends it before anything about the reopened document. The
    /// first unversioned publish is taken as the reply; only an empty one is
    /// ignored, because a non-empty one is real news about the file, as it is
    /// for a closed document.
    pub(super) fn is_late_close_reply(
        &mut self,
        key: &ServerKey,
        file: &Path,
        versioned: bool,
        diagnostics_empty: bool,
    ) -> bool {
        if self.late_close_replies.is_empty()
            || self
                .late_close_replies
                .remove(&(key.clone(), file.to_path_buf()))
                .is_none()
        {
            return false;
        }
        if versioned {
            return false;
        }
        self.close_answering_servers.insert(key.clone());
        diagnostics_empty
    }

    pub(super) fn note_accepted_push_receipt(
        &mut self,
        key: &ServerKey,
        file: &Path,
        order: Option<u64>,
    ) {
        if let Some(store) = self.documents.get_mut(key) {
            store.note_diagnostic_receipt(file, order);
        }
        self.diagnostics.note_push_receipt(key, file, order);
    }

    fn record_compiler_push(
        &mut self,
        key: &ServerKey,
        file: &Path,
        rows: &[StoredDiagnostic],
        order: Option<u64>,
    ) {
        // The completed-check cache tracks the full result independently of
        // the least-recently-used working set of open documents and the
        // document report that may already be current.
        if let Some(cache) = self
            .clients
            .get_mut(key)
            .and_then(|client| client.completed_rust_check.as_mut())
        {
            cache.record_push(file, rows, order);
        }
    }

    pub(super) fn has_current_open_diagnostic_certificate(
        &self,
        key: &ServerKey,
        file: &Path,
    ) -> bool {
        // A closed file's pull is a workspace snapshot, not proof of the open
        // text. A changed push for it can reflect a dependency change and must
        // still trigger a fresh pull rather than being ignored.
        if !self
            .documents
            .get(key)
            .is_some_and(|store| store.is_open(file))
        {
            return false;
        }
        self.diagnostics
            .report_for_server_file(key, file)
            .is_some_and(|entry| {
                !entry.provisional
                    && (entry.from_document_pull || !entry.from_receive_order)
                    && self.report_describes_current_text(key, file, entry)
            })
    }

    pub(super) fn confirmed_document_hash(
        &self,
        key: &ServerKey,
        file: &Path,
        version: Option<i32>,
    ) -> Option<[u8; 32]> {
        self.documents
            .get(key)
            .and_then(|store| store.entry(file))
            .filter(|document| Some(document.version) == version)
            .and_then(|document| document.content_hash)
    }

    pub(super) fn document_has_versioned_diagnostics(&self, key: &ServerKey, file: &Path) -> bool {
        self.documents
            .get(key)
            .and_then(|store| store.entry(file))
            .is_some_and(|document| document.has_versioned_diagnostics)
    }

    pub(super) fn version_for_unversioned_push(
        &self,
        key: &ServerKey,
        file: &Path,
        receive_order: Option<u64>,
    ) -> Option<i32> {
        let client = self.clients.get(key)?;
        if client
            .diagnostic_capabilities_for_file(file)?
            .pull_diagnostics
        {
            return None;
        }
        let store = self.documents.get(key)?;
        let document = store.entry(file)?;
        if document.has_versioned_diagnostics
            || receive_order? <= document.sync_order?
            || document.content_hash.is_none()
            || document.content_hash != file_content_hash(file)
        {
            return None;
        }
        Some(document.version)
    }

    pub(super) fn begin_versionless_push_settle(&mut self, key: &ServerKey, file: &Path) {
        // A quiet window lets a newer report replace an old one that arrived
        // after didChange. If the server takes over 300 ms to send the newer
        // report, the old one may still be accepted: receipt order cannot
        // identify the analyzed text without a version.
        let settles_at = Instant::now() + VERSIONLESS_PUSH_SETTLE;
        self.diagnostics.mark_receive_order(key, file, settles_at);
        self.versionless_push_settle_at = Some(
            self.versionless_push_settle_at
                .map_or(settles_at, |earliest| earliest.min(settles_at)),
        );
    }

    /// When a push-only producer's report can next become current without any
    /// further server traffic. Callers must still revalidate content and time.
    pub fn push_settles_at(&self, key: &ServerKey, file: &Path) -> Option<Instant> {
        self.diagnostics
            .report_for_server_file(key, file)
            .filter(|entry| !entry.stale)
            .and_then(|entry| entry.push_settles_at)
    }

    pub(super) fn certify_report_content(
        &mut self,
        key: &ServerKey,
        file: &Path,
        version: Option<i32>,
    ) {
        let hash = self.confirmed_document_hash(key, file, version);
        self.diagnostics.certify_content(key, file, hash);
        if hash.is_none() {
            self.diagnostics.mark_stale_for_server_file(key, file);
        }
    }
}
