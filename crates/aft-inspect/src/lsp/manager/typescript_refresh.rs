use super::*;
use crate::lsp::typescript_diagnostics::{start_semantic_command, start_semantic_request};
use parking_lot::Mutex;

const RELOAD_PROJECTS: &str = "reloadProjects";
const SERVER_STATUS: &str = "status";
const MAX_REMEMBERED_PROJECTS: usize = 256;

fn reload_needs_status_fence(kind: &ServerKind) -> bool {
    let ServerKind::TypeScript(version) = kind else {
        return false;
    };
    // tsserver started acknowledging reloadProjects in TypeScript 5.6. A
    // user-configured bridge may run an older SDK without identifying it to AFT.
    let Some(version) = version else {
        return true;
    };
    let mut parts = version.split('.');
    let major = parts.next().and_then(|part| part.parse::<u32>().ok());
    let minor = parts.next().and_then(|part| part.parse::<u32>().ok());
    !matches!((major, minor), (Some(6..), _) | (Some(5), Some(6..)))
}

#[derive(Clone, Copy)]
pub(crate) struct TypescriptRefreshEpoch(ServerInstanceId, u64);

#[derive(Default)]
pub(in crate::lsp) struct TypescriptProjectCache {
    verified: HashMap<PathBuf, (blake3::Hash, u64)>,
    verification_order: u64,
    reloading: bool,
}

impl TypescriptProjectCache {
    fn matches(&self, project: &Path, snapshot: Option<blake3::Hash>) -> bool {
        snapshot.is_some() && self.verified.get(project).map(|(hash, _)| *hash) == snapshot
    }

    fn remember(&mut self, project: &Path, snapshot: Option<blake3::Hash>) {
        let Some(snapshot) = snapshot else {
            self.verified.remove(project);
            return;
        };
        if self.verified.len() == MAX_REMEMBERED_PROJECTS && !self.verified.contains_key(project) {
            let oldest = self
                .verified
                .iter()
                .min_by_key(|(_, (_, order))| *order)
                .unwrap()
                .0
                .clone();
            self.verified.remove(&oldest);
        }
        self.verification_order += 1;
        self.verified
            .insert(project.to_path_buf(), (snapshot, self.verification_order));
    }
}

impl LspManager {
    pub(crate) fn refresh_typescript_projects<'a>(
        manager: &Mutex<Self>,
        key: &ServerKey,
        inputs: impl Iterator<Item = (&'a Path, Option<blake3::Hash>)> + Clone,
        deadline: Instant,
    ) -> Result<TypescriptRefreshEpoch, LspError> {
        let not_ready =
            || LspError::ServerNotReady("TypeScript project reload did not finish".into());
        let fence_reload = reload_needs_status_fence(&key.kind);
        let (epoch, request) = {
            let mut lsp = manager.lock();
            lsp.deliver_pending_watched_backlog();
            let client = lsp.clients.get(key).ok_or_else(not_ready)?;
            let cache = &client.typescript_scoped_inputs;
            if Instant::now() >= deadline || lsp.starting.contains_key(key) || cache.reloading {
                return Err(not_ready());
            }
            // Before the first didOpen, tsserver has no old project graph to
            // reload. The first open reads the inputs we just probed.
            if !lsp
                .documents
                .get(key)
                .is_some_and(DocumentStore::has_opened_document)
                || inputs
                    .clone()
                    .all(|(project, hash)| cache.matches(project, hash))
            {
                return Ok(TypescriptRefreshEpoch(
                    client.instance,
                    client.watched_epoch,
                ));
            }

            lsp.invalidate_server_diagnostics(key);
            let client = lsp.clients.get_mut(key).unwrap();
            let cache = &mut client.typescript_scoped_inputs;
            for (project, hash) in inputs {
                if !cache.matches(project, hash) {
                    cache.remember(project, None);
                }
            }
            client.watched_epoch = client.watched_epoch.wrapping_add(1);
            let epoch = TypescriptRefreshEpoch(client.instance, client.watched_epoch);
            // tsserver's reloadProjects command takes no project selector.
            let request = start_semantic_command(
                client,
                RELOAD_PROJECTS,
                serde_json::json!({}),
                !fence_reload,
            )?;
            client.typescript_scoped_inputs.reloading = true;
            (epoch, request)
        };

        // Wait without holding the manager lock. If the reload may not reply,
        // wait for status on the same semantic server after the bridge queues
        // the reload. The status reply proves the server processed it first.
        let ack_command = if fence_reload {
            SERVER_STATUS
        } else {
            RELOAD_PROJECTS
        };
        let response = (|| {
            let queued = request.wait(deadline.saturating_duration_since(Instant::now()))?;
            if !fence_reload {
                return Ok(queued);
            }
            let barrier = {
                let mut lsp = manager.lock();
                let client = lsp
                    .clients
                    .get_mut(key)
                    .filter(|client| (client.instance, client.watched_epoch) == (epoch.0, epoch.1))
                    .ok_or_else(not_ready)?;
                if Instant::now() >= deadline {
                    return Err(not_ready());
                }
                start_semantic_request(client, SERVER_STATUS, serde_json::json!({}))?
            };
            barrier.wait(deadline.saturating_duration_since(Instant::now()))
        })();
        let mut lsp = manager.lock();
        let client = lsp
            .clients
            .get_mut(key)
            .filter(|client| client.instance == epoch.0)
            .ok_or_else(not_ready)?;
        client.typescript_scoped_inputs.reloading = false;
        let response = response?;
        if response["type"] != "response"
            || response["command"] != ack_command
            || response["success"] != true
            || client.watched_epoch != epoch.1
        {
            return Err(not_ready());
        }
        Ok(epoch)
    }

    pub(crate) fn finish_typescript_project_refresh<'a>(
        &mut self,
        key: &ServerKey,
        epoch: TypescriptRefreshEpoch,
        inputs: impl IntoIterator<Item = (&'a Path, Option<blake3::Hash>)>,
    ) -> bool {
        let Some(client) = self.clients.get_mut(key) else {
            return false;
        };
        let cache = &mut client.typescript_scoped_inputs;
        if (client.instance, client.watched_epoch) != (epoch.0, epoch.1) || cache.reloading {
            return false;
        }
        for (project, verified) in inputs {
            cache.remember(project, verified);
        }
        true
    }

    #[cfg(all(test, unix))]
    pub(crate) fn typescript_refresh_epoch_for_test(&self, key: &ServerKey) -> Option<u64> {
        self.watched_epoch(key).map(|(_, epoch)| epoch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_or_unknown_typescript_needs_a_status_reply_to_fence_a_reload() {
        assert!(reload_needs_status_fence(&ServerKind::TypeScript(None)));
        for version in ["4.9.5", "5.0.4", "5.5.4", "5", "unknown"] {
            assert!(
                reload_needs_status_fence(&ServerKind::TypeScript(Some(version.into()))),
                "{version}"
            );
        }
        for version in ["5.6.3", "5.9.3", "6.0.2"] {
            assert!(
                !reload_needs_status_fence(&ServerKind::TypeScript(Some(version.into()))),
                "{version}"
            );
        }
    }

    #[test]
    fn evicts_the_oldest_verified_project() {
        let mut cache = TypescriptProjectCache::default();
        let hash = Some(blake3::hash(b"verified"));
        for i in 0..MAX_REMEMBERED_PROJECTS {
            cache.remember(Path::new(&format!("project-{i}")), hash);
        }
        cache.remember(Path::new("project-0"), hash);
        cache.remember(Path::new("new-project"), hash);
        assert_eq!(cache.verified.len(), MAX_REMEMBERED_PROJECTS);
        assert!(cache.matches(Path::new("project-0"), hash));
        assert!(!cache.matches(Path::new("project-1"), hash));
        assert!(cache.matches(Path::new("new-project"), hash));
    }
}
