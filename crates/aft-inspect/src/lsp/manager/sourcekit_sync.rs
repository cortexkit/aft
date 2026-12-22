use super::*;
use crate::lsp::client::PendingLspRequest;
use crate::lsp::sourcekit::LegacyWait;

enum SynchronizeIndex {}

impl lsp_types::request::Request for SynchronizeIndex {
    type Params = serde_json::Value;
    type Result = serde_json::Value;

    const METHOD: &'static str = "workspace/synchronize";
}

pub(crate) struct SourceKitSync {
    instance: ServerInstanceId,
    change: u64,
    pending: PendingLspRequest,
}

pub(crate) struct SourceKitSyncReply {
    instance: ServerInstanceId,
    change: u64,
    result: Result<serde_json::Value, LspError>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceKitLegacyWait(ServerInstanceId, LegacyWait);

impl SourceKitSync {
    pub(crate) fn wait(self, deadline: Instant) -> SourceKitSyncReply {
        SourceKitSyncReply {
            instance: self.instance,
            change: self.change,
            result: self.pending.wait_for_background_work(deadline),
        }
    }
}

impl LspManager {
    pub(crate) fn begin_sourcekit_sync(&mut self, key: &ServerKey) -> Option<SourceKitSync> {
        let client = self.clients.get_mut(key)?;
        let change = client.sourcekit_index.begin_synchronization()?;
        // index=true also waits for build-server updates, without using the
        // separate experimental buildServerUpdates parameter.
        match client.start_request::<SynchronizeIndex>(serde_json::json!({"index": true})) {
            Ok(pending) => Some(SourceKitSync {
                instance: client.instance,
                change,
                pending,
            }),
            Err(_) => {
                client.sourcekit_index.end_synchronization(change);
                None
            }
        }
    }

    pub(crate) fn finish_sourcekit_sync(&mut self, key: &ServerKey, reply: SourceKitSyncReply) {
        self.deliver_pending_watched_backlog();
        self.drain_events();
        let Some(client) = self
            .clients
            .get_mut(key)
            .filter(|client| client.instance == reply.instance && !client.watched_stale())
        else {
            return;
        };
        client.sourcekit_index.end_synchronization(reply.change);
        match reply.result {
            Err(LspError::ServerError { code: -32601, .. }) => {
                client.sourcekit_index.synchronization_unsupported();
            }
            Ok(value)
                if value.is_null() || value.as_object().is_some_and(|value| value.is_empty()) =>
            {
                let order = client.observed_wire_order();
                if client
                    .sourcekit_index
                    .finish_synchronization(reply.change, order)
                {
                    // A reply to a pull sent before synchronization cannot
                    // bring back diagnostics from the old dependency module.
                    client.watched_epoch = client.watched_epoch.wrapping_add(1);
                    self.invalidate_server_diagnostics(key);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn refresh_sourcekit_document_after_index(
        &mut self,
        key: &ServerKey,
        file: &Path,
    ) -> Result<(), LspError> {
        if key.kind != ServerKind::SourceKit {
            return Ok(());
        }
        let Some(client) = self.clients.get(key) else {
            return Ok(());
        };
        let Some(document) = self.documents.get(key).and_then(|store| store.entry(file)) else {
            return Ok(());
        };
        let index = &client.sourcekit_index;
        let opened_before = |floor| document.sync_order.is_none_or(|order| order <= floor);
        let needs_reopen = index.synchronized_floor().is_some_and(opened_before)
            || index.legacy_refresh_floor().is_some_and(opened_before)
            || index.legacy_edit_floor().is_some_and(opened_before)
            || (index.completed_index_floor().is_some_and(opened_before)
                && !client.uses_document_pull(Some(file))
                && !self.has_diagnostic_report_for_server_file(key, file));
        if needs_reopen {
            // Reopen to invalidate the old report and its document version.
            // A push-only server may not publish again until it sees didOpen.
            let keys = std::slice::from_ref(key);
            self.close_inspect_documents(file, keys)?;
            self.diagnostics.clear_for_server_file(key, file);
            self.open_document_for_servers(file, keys)?;
        }
        Ok(())
    }

    pub(crate) fn sourcekit_legacy_wait(&self, key: &ServerKey) -> Option<SourceKitLegacyWait> {
        let client = self.clients.get(key)?;
        Some(SourceKitLegacyWait(
            client.instance,
            client.sourcekit_index.legacy_wait()?,
        ))
    }

    /// Return true only if reports already collected may be used.
    pub(crate) fn finish_sourcekit_legacy_wait(
        &mut self,
        key: &ServerKey,
        stamp: SourceKitLegacyWait,
    ) -> bool {
        let Some(client) = self
            .clients
            .get_mut(key)
            .filter(|client| client.instance == stamp.0)
        else {
            return false;
        };
        let order = client.observed_wire_order();
        match client.sourcekit_index.finish_legacy_wait(stamp.1, order) {
            Some(false) => true,
            Some(true) => {
                client.watched_epoch = client.watched_epoch.wrapping_add(1);
                self.invalidate_server_diagnostics(key);
                false
            }
            None => false,
        }
    }
}
