use super::*;
use crate::lsp::client::PendingLspRequest;
use lsp_types::{request::ExecuteCommand, ExecuteCommandParams};
use parking_lot::Mutex;

#[path = "pyright_refresh/inputs.rs"]
mod inputs;

pub(in crate::lsp) const RESTART_PYRIGHT: &str = "pyright.restartserver";

/// A pre-analysis snapshot is reusable only after this instance and epoch
/// answer a scoped diagnostic request. In particular, do not advance the
/// baseline just because an attempt to refresh the analysis was made.
pub(crate) struct PyrightRefresh {
    epoch: (ServerInstanceId, u64),
    inputs: Option<blake3::Hash>,
    boundary: PathBuf,
}

impl PyrightRefresh {
    pub(crate) fn prepare(
        manager: &Mutex<LspManager>,
        key: &ServerKey,
        boundary: &Path,
        deadline: Instant,
    ) -> Result<Option<Self>, LspError> {
        let Some(epoch) = manager.lock().pyright_refresh_epoch(key) else {
            return Ok(None);
        };
        let inputs = inputs::snapshot(&key.root, boundary, deadline);
        let (epoch, request) = manager
            .lock()
            .begin_pyright_refresh(key, epoch, inputs, deadline)?;
        if let Some(request) = request {
            request.wait(deadline.saturating_duration_since(Instant::now()))?;
            // Pulls must follow the reply, not merely the command's write to stdin.
            let mut lsp = manager.lock();
            lsp.drain_events();
            lsp.rearm_pyright_push_after_refresh(key, epoch)?;
        }
        Ok(Some(Self {
            epoch,
            inputs,
            boundary: boundary.to_path_buf(),
        }))
    }

    pub(crate) fn is_current(&self, lsp: &LspManager, key: &ServerKey) -> bool {
        lsp.watched_epoch(key) == Some(self.epoch)
    }

    pub(crate) fn inputs_still_current(&self, key: &ServerKey, deadline: Instant) -> bool {
        self.inputs.is_none_or(|before| {
            inputs::snapshot(&key.root, &self.boundary, deadline) == Some(before)
        })
    }

    pub(crate) fn invalidate(self, lsp: &mut LspManager, key: &ServerKey) {
        if self.is_current(lsp, key) {
            lsp.invalidate_server_diagnostics(key);
            let client = lsp.clients.get_mut(key).unwrap();
            client.pyright_scoped_inputs = None;
            client.watched_epoch = client.watched_epoch.wrapping_add(1);
        }
    }

    pub(crate) fn remember(self, lsp: &mut LspManager, key: &ServerKey) {
        if self.is_current(lsp, key) {
            if let Some(client) = lsp.clients.get_mut(key) {
                client.pyright_scoped_inputs = self.inputs;
            }
        }
    }
}

impl LspManager {
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn pyright_refresh_epoch_for_test(
        &self,
        key: &ServerKey,
    ) -> Option<(ServerInstanceId, u64)> {
        self.pyright_refresh_epoch(key)
    }

    fn pyright_refresh_epoch(&self, key: &ServerKey) -> Option<(ServerInstanceId, u64)> {
        let client = self.clients.get(key)?;
        (key.kind == ServerKind::Python && client.supports_pyright_restart)
            .then_some((client.instance, client.watched_epoch))
    }

    fn begin_pyright_refresh(
        &mut self,
        key: &ServerKey,
        expected_epoch: (ServerInstanceId, u64),
        inputs: Option<blake3::Hash>,
        deadline: Instant,
    ) -> Result<((ServerInstanceId, u64), Option<PendingLspRequest>), LspError> {
        if self.pyright_refresh_epoch(key) != Some(expected_epoch) || Instant::now() >= deadline {
            return Err(LspError::ServerNotReady(
                "Pyright refresh is no longer current".into(),
            ));
        }
        if inputs.is_some() && self.clients[key].pyright_scoped_inputs == inputs {
            return Ok((expected_epoch, None));
        }

        // Clear our stale rows and incremental result IDs along with Pyright's
        // caches. A failed refresh must not make any earlier pull usable again.
        self.invalidate_server_diagnostics(key);
        let client = self.clients.get_mut(key).unwrap();
        client.pyright_scoped_inputs = None;
        client.watched_epoch = client.watched_epoch.wrapping_add(1);
        let epoch = (client.instance, client.watched_epoch);

        let open = self.documents.get(key).map(|store| {
            store
                .open_documents()
                .into_iter()
                .cloned()
                .collect::<Vec<_>>()
        });
        for file in open.into_iter().flatten() {
            if Instant::now() >= deadline {
                return Err(LspError::ServerNotReady(
                    "Pyright refresh exceeded the deadline".into(),
                ));
            }
            self.resync_drifted_document(&file, std::slice::from_ref(key))?;
        }
        let request = self
            .clients
            .get_mut(key)
            .unwrap()
            .start_request::<ExecuteCommand>(ExecuteCommandParams {
                command: RESTART_PYRIGHT.into(),
                arguments: Vec::new(),
                work_done_progress_params: Default::default(),
            })?;
        Ok((epoch, Some(request)))
    }

    fn rearm_pyright_push_after_refresh(
        &mut self,
        key: &ServerKey,
        epoch: (ServerInstanceId, u64),
    ) -> Result<(), LspError> {
        if self.pyright_refresh_epoch(key) != Some(epoch) {
            return Err(LspError::ServerNotReady(
                "Pyright refresh is no longer current".into(),
            ));
        }
        let client = &self.clients[key];
        if let Some(store) = self.documents.get_mut(key) {
            // Pyright can suppress a push when reanalysis leaves the report
            // unchanged. Send a new document version so push-only files can
            // replace the old reports AFT withdrew before the restart.
            store.mark_for_analysis_resync(|file| !client.uses_document_pull(Some(file)));
        }
        Ok(())
    }
}
