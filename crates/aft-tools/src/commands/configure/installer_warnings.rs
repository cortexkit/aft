use super::{ConfigureWarningWork, InstallerSnapshot, LspWarningCandidates};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub(super) fn binary(warning: &Value) -> &str {
    warning["binary"].as_str().expect("missing binary warning")
}

pub(super) fn is_inflight(snapshot: &InstallerSnapshot, root: &Path, binary: &str) -> bool {
    snapshot
        .inflight_by_root
        .get(root)
        .is_some_and(|binaries| binaries.contains(binary))
}

pub(super) struct HeldWarnings {
    work: ConfigureWarningWork,
    candidates: Arc<LspWarningCandidates>,
    pending: HashMap<String, Value>,
}

impl HeldWarnings {
    pub(super) fn new(
        work: ConfigureWarningWork,
        mut candidates: LspWarningCandidates,
        pending: HashMap<String, Value>,
    ) -> Self {
        candidates
            .builtins
            .retain(|(_, binary), _| pending.contains_key(binary));
        candidates
            .custom
            .retain(|(_, binary), _| pending.contains_key(binary));
        candidates.biome_memo = Default::default();
        Self {
            work,
            candidates: Arc::new(candidates),
            pending,
        }
    }

    pub(super) async fn deliver(mut self, mut route: watch::Receiver<()>) {
        let installer = &self.work.installer.0;
        let mut publications = installer.subscribe();
        while self.work.is_current() && route.has_changed().is_ok() {
            let snapshot = installer.snapshot();
            let settled: HashSet<_> = self
                .pending
                .keys()
                .filter(|binary| !is_inflight(&snapshot, &self.work.installer_root, binary))
                .cloned()
                .collect();
            if !settled.is_empty() {
                let revision = snapshot.revision;
                let candidates = Arc::clone(&self.candidates);
                let config = Arc::clone(&self.work.config);
                // Resolution can touch the filesystem. Only that short check
                // uses a blocking thread; the install wait itself is async.
                let Ok((settled, missing)) = tokio::task::spawn_blocking(move || {
                    let missing = candidates
                        .warnings_matching(&config, &snapshot, |binary| settled.contains(binary));
                    (settled, missing)
                })
                .await
                else {
                    return;
                };
                if !self.work.is_current() || route.has_changed().is_err() {
                    return;
                }
                if installer.snapshot().revision != revision {
                    continue;
                }
                let warnings: Vec<_> = missing
                    .iter()
                    .filter_map(|warning| self.pending.remove(binary(warning)))
                    .collect();
                for binary in settled {
                    self.pending.remove(&binary);
                }
                if !warnings.is_empty() && self.work.send(warnings).is_err() {
                    return;
                }
                if self.pending.is_empty() {
                    return;
                }
            }
            tokio::select! {
                _ = route.changed() => return,
                update = publications.changed() => if update.is_err() { return },
                // The configure generation can change without installer work.
                _ = tokio::time::sleep(Duration::from_secs(1)) => {},
            }
        }
    }
}
