use super::{
    detect_missing_tools_for_languages, signal_configure_deferred_walk_start_for_test,
    ConfigureWarningWork, FileServerSelection, InstallerSnapshot, LspWarningCandidates,
    WarningBoundary,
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
        {
            let project_root = self.config.project_root.as_deref();
            let mut selection = FileServerSelection::new(&self.config);
            self.visit_source_paths(
                |path| {
                    if let Some(language) = detect_language(path) {
                        languages.insert(language);
                    }
                    lsp.observe(path, project_root, selection.for_file(path));
                },
                #[cfg(test)]
                &mut boundary,
            );
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::lsp::registry::builtin_servers;
    use aft_engine::context::App;
    use std::{fs, sync::atomic::AtomicU64};
    use tokio::io::AsyncReadExt;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn configure_held_warning_distinguishes_auto_install_off_from_server_disabled() {
        for disable_server in [false, true] {
            let (proxy, client) = super::super::tests::stall_github_requests().await;
            let cache = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            let root = aft_engine::path_identity::canonicalize_normalized(project.path());
            fs::write(root.join("main.tex"), "\\documentclass{article}\n").unwrap();
            fs::write(root.join(".texlabroot"), "").unwrap();
            let app = App::new_with_lsp_installer_for_test(aft_engine::LspInstallerInputs {
                client,
                registry: "https://npm-fixture.invalid".parse().unwrap(),
                npm_candidates: Vec::new(),
                cache_root: cache.path().to_owned(),
                github_token: None,
                lease_window: Duration::from_secs(60),
                clock: Arc::new(|| std::time::SystemTime::now().into()),
            })
            .unwrap();
            let mut config = Config {
                project_root: Some(root.clone()),
                ..Config::default()
            };
            let state = app.installer_state();
            app.post_lsp_install_settings(1, &config);
            let ticket = app.request_lsp_install(root.clone()).unwrap();
            let (mut stalled, _) = tokio::time::timeout(Duration::from_secs(30), proxy.accept())
                .await
                .unwrap()
                .unwrap();
            let mut connect = [0; 31];
            tokio::time::timeout(Duration::from_secs(30), stalled.read_exact(&mut connect))
                .await
                .unwrap()
                .unwrap();
            assert!(connect.starts_with(b"CONNECT api.github.com:443 "));

            let (tx, rx) = crossbeam_channel::unbounded();
            let work = ConfigureWarningWork {
                root: root.clone(),
                installer_root: root.clone(),
                installer: (state.clone(), ticket),
                config: Arc::new(config.clone()),
                generation_flag: Arc::new(AtomicU64::new(1)),
                generation: 1,
                tx,
                session_id: None,
            };
            let mut candidates = LspWarningCandidates::default();
            let mut server = builtin_servers()
                .into_iter()
                .find(|def| def.binary == "texlab")
                .unwrap();
            // Resolve a known-missing executable even on a host with Texlab installed.
            server.binary = root
                .join("unavailable-texlab")
                .to_string_lossy()
                .into_owned();
            candidates.builtins.insert(
                ("texlab".into(), "texlab".into()),
                HashMap::from([(Some(root.clone()), server)]),
            );
            let snapshot = state.snapshot();
            assert!(is_inflight(&snapshot, &root, "texlab"));
            let pending: HashMap<_, _> = candidates
                .warnings_matching(&config, &snapshot, false, |_| true)
                .into_iter()
                .map(|warning| (binary(&warning).to_owned(), warning))
                .collect();
            assert!(pending.contains_key("texlab"));
            let held = HeldWarnings::new(work, candidates, pending);
            let route = app.lsp_install_warning_route(root, None);

            if disable_server {
                config.lsp_install_disabled.insert("texlab".into());
            } else {
                config.lsp_auto_install = false;
            }
            app.post_lsp_install_settings(2, &config);
            tokio::time::timeout(Duration::from_secs(30), held.deliver(route))
                .await
                .expect("settings change settles the held warning");

            let warnings: Vec<_> = rx
                .try_iter()
                .flat_map(|(_, frame)| frame.warnings)
                .collect();
            assert_eq!(warnings.len(), usize::from(!disable_server), "{warnings:?}");
            if let Some(warning) = warnings.first() {
                assert_eq!(warning["kind"], "lsp_binary_missing");
                assert_eq!(warning["binary"], "texlab");
            }
        }
    }
}
