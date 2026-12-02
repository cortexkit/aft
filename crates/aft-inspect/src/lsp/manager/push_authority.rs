use super::*;

const VERSIONLESS_PUSH_SETTLE: Duration = Duration::from_millis(300);

impl LspManager {
    pub(super) fn has_current_push_or_pull_certificate(
        &self,
        key: &ServerKey,
        file: &Path,
    ) -> bool {
        self.diagnostics
            .report_for_server_file(key, file)
            .is_some_and(|entry| {
                !entry.provisional
                    && (entry.from_document_pull || !entry.from_receive_order)
                    && self.report_matches_current_content(key, file, entry)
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
        if store.needs_explicit_diagnostic_proof(file)
            || document.has_versioned_diagnostics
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
