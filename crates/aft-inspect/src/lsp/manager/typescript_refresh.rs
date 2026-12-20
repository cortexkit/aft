use super::*;
use crate::lsp::typescript_diagnostics::start_semantic_request;
use parking_lot::Mutex;

const RELOAD_PROJECTS: &str = "reloadProjects";

impl LspManager {
    pub(crate) fn refresh_typescript_projects(
        manager: &Mutex<Self>,
        key: &ServerKey,
        inputs: Option<blake3::Hash>,
        deadline: Instant,
    ) -> Result<(), LspError> {
        let not_ready =
            || LspError::ServerNotReady("TypeScript project reload did not finish".into());
        let (epoch, request) = {
            let mut lsp = manager.lock();
            lsp.deliver_pending_watched_backlog();
            let client = lsp.clients.get(key).ok_or_else(not_ready)?;
            if Instant::now() >= deadline || lsp.starting.contains_key(key) {
                return Err(not_ready());
            }
            if inputs.is_some() && client.typescript_scoped_inputs == inputs {
                return Ok(());
            }

            lsp.invalidate_server_diagnostics(key);
            let client = lsp.clients.get_mut(key).unwrap();
            client.typescript_scoped_inputs = None;
            client.watched_epoch = client.watched_epoch.wrapping_add(1);
            let epoch = (client.instance, client.watched_epoch);
            let request = start_semantic_request(client, RELOAD_PROJECTS, serde_json::json!({}))?;
            (epoch, request)
        };

        // The semantic requests must follow the reload response, not merely
        // the command's write. Do not hold the manager lock while waiting.
        let response = request.wait(deadline.saturating_duration_since(Instant::now()))?;
        if response["type"] != "response"
            || response["command"] != RELOAD_PROJECTS
            || response["success"] != true
        {
            return Err(not_ready());
        }
        let mut lsp = manager.lock();
        if lsp.watched_epoch(key) != Some(epoch) {
            return Err(not_ready());
        }
        lsp.clients.get_mut(key).unwrap().typescript_scoped_inputs = inputs;
        Ok(())
    }

    #[cfg(all(test, unix))]
    pub(crate) fn typescript_refresh_epoch_for_test(&self, key: &ServerKey) -> Option<u64> {
        self.watched_epoch(key).map(|(_, epoch)| epoch)
    }
}
