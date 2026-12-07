use super::{
    detect_missing_tools_for_languages, signal_configure_deferred_walk_start_for_test,
    ConfigureWarningWork, InstallerSnapshot, LspWarningCandidates, WarningBoundary,
};
use crate::parser::detect_language;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

fn binary(warning: &Value) -> &str {
    warning["binary"].as_str().expect("missing binary warning")
}

pub(super) fn is_inflight(snapshot: &InstallerSnapshot, root: &Path, binary: &str) -> bool {
    snapshot
        .inflight_by_root
        .get(root)
        .is_some_and(|binaries| binaries.contains(binary))
}

impl ConfigureWarningWork {
    // Per-call observers let tests supersede a worker at real work boundaries;
    // production supplies a no-op observer rather than a process-wide delay.
    pub(super) fn run_with_follow_up(
        self,
        mut boundary: impl FnMut(WarningBoundary),
    ) -> Option<HeldWarnings> {
        let current = || self.is_current();
        boundary(WarningBoundary::Discovery);
        if !current() {
            return None;
        }
        boundary(WarningBoundary::Walking);
        signal_configure_deferred_walk_start_for_test();
        let mut languages = HashSet::new();
        let mut lsp = LspWarningCandidates::default();
        self.visit_source_paths(
            |path| {
                if let Some(language) = detect_language(path) {
                    languages.insert(language);
                }
                lsp.observe(path, &self.config);
            },
            #[cfg(test)]
            &mut boundary,
        );
        boundary(WarningBoundary::Tools);
        if !current() {
            return None;
        }
        boundary(WarningBoundary::ParsingTools);
        let mut warnings = detect_missing_tools_for_languages(&languages, &self.config)
            .into_iter()
            .map(|warning| json!(warning))
            .collect::<Vec<_>>();
        let (installer, ticket) = &self.installer;
        installer.wait_settled(ticket, current);
        if !current() {
            return None;
        }
        let snapshot = installer.snapshot();
        boundary(WarningBoundary::Lsp);
        if !current() {
            return None;
        }
        boundary(WarningBoundary::ResolvingLsp);
        let mut held = HashMap::new();
        for warning in lsp.warnings_matching(&self.config, &snapshot, false, |_| true) {
            let binary = binary(&warning);
            if is_inflight(&snapshot, &self.installer_root, binary) {
                held.insert(binary.to_owned(), warning);
            } else {
                warnings.push(warning);
            }
        }
        boundary(WarningBoundary::Publication);
        // The consumer still filters the check/send race; obsolete discovery
        // must not knowingly queue a frame.
        if !current() {
            return None;
        }
        self.send(warnings).ok()?;
        (!held.is_empty()).then_some(HeldWarnings::new(self, lsp, held))
    }

    fn send(&self, warnings: Vec<Value>) -> Result<(), ()> {
        let frame = crate::protocol::ConfigureWarningsFrame::new_with_session_id(
            self.session_id.clone(),
            self.root.display().to_string(),
            warnings,
        );
        self.tx.send((self.generation, frame)).map_err(|_| ())
    }
}

pub(super) struct HeldWarnings {
    work: ConfigureWarningWork,
    candidates: Arc<LspWarningCandidates>,
    pending: HashMap<String, Value>,
}

impl HeldWarnings {
    fn new(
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
                    let missing =
                        candidates.warnings_matching(&config, &snapshot, true, |binary| {
                            settled.contains(binary)
                        });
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
