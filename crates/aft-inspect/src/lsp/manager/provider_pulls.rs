use super::*;
use crate::lsp::client::PendingLspRequest;
use crate::lsp::diagnostics::{ProviderResults, ProviderStamp};
use lsp_types::{DocumentDiagnosticReport, DocumentDiagnosticReportResult};

pub(super) struct RegisteredPulls {
    instance: ServerInstanceId,
    wait_until: Instant,
    pulls: Vec<(u64, ProviderPull)>,
}

enum ProviderPull {
    InFlight(PendingLspRequest),
    Replied(Result<serde_json::Value, LspError>),
}

pub(super) fn request_deadline(deadline: Option<Instant>, timeout: Duration) -> Instant {
    let limit = Instant::now() + timeout;
    deadline.map_or(limit, |deadline| deadline.min(limit))
}

impl DocumentPull {
    /// Wait for the server's reply without holding the manager lock.
    /// [`LspManager::finish_document_pull`] then stores the result.
    pub(crate) fn wait(mut self) -> Self {
        let state = std::mem::replace(
            &mut self.state,
            DocumentPullState::Done(PullFileOutcome::PullNotSupported),
        );
        self.state = match state {
            DocumentPullState::InFlight {
                request,
                wait_until,
            } => DocumentPullState::Replied(
                request.wait(wait_until.saturating_duration_since(Instant::now())),
            ),
            DocumentPullState::Registered(pulls) => {
                DocumentPullState::Registered(pulls.wait(&self))
            }
            settled => settled,
        };
        self
    }
}

impl RegisteredPulls {
    pub(super) fn new(
        instance: ServerInstanceId,
        requests: Vec<(u64, Result<PendingLspRequest, LspError>)>,
        wait_until: Instant,
    ) -> Self {
        let pulls = requests
            .into_iter()
            .map(|(id, request)| {
                (
                    id,
                    match request {
                        Ok(request) => ProviderPull::InFlight(request),
                        Err(error) => ProviderPull::Replied(Err(error)),
                    },
                )
            })
            .collect();
        Self {
            instance,
            wait_until,
            pulls,
        }
    }

    fn wait(mut self, document: &DocumentPull) -> Self {
        self.pulls = self
            .pulls
            .into_iter()
            .map(|(id, pull)| {
                (
                    id,
                    match pull {
                        ProviderPull::InFlight(request) => {
                            let reply = request
                                .wait(self.wait_until.saturating_duration_since(Instant::now()));
                            match &reply {
                                Ok(value) => slog_info!(
                                    "lsp_protocol server={} root={} instance={:?} method=textDocument/diagnostic event=received file={} document_version={:?} provider_generation={} report_kind={} diagnostics={:?}",
                                    document.key.kind.id_str(),
                                    document.key.root.display(),
                                    self.instance,
                                    document.canonical_path.display(),
                                    document.document_version,
                                    id,
                                    value["kind"].as_str().unwrap_or("unknown"),
                                    value["items"].as_array().map(Vec::len),
                                ),
                                Err(error) => slog_info!(
                                    "lsp_protocol server={} root={} instance={:?} method=textDocument/diagnostic event=failed file={} document_version={:?} provider_generation={} error={error}",
                                    document.key.kind.id_str(),
                                    document.key.root.display(),
                                    self.instance,
                                    document.canonical_path.display(),
                                    document.document_version,
                                    id,
                                ),
                            }
                            ProviderPull::Replied(reply)
                        }
                        settled => settled,
                    },
                )
            })
            .collect();
        self
    }
}

impl LspManager {
    pub(super) fn drain_before_ingesting_document_report(
        &mut self,
        kind: &ServerKind,
        report: &DocumentDiagnosticReportResult,
    ) {
        // A full pull supersedes any diagnostics the server pushed before
        // replying. For SourceKit, even an unchanged reply can restore cached
        // rows discarded at index completion, so apply its progress first.
        if *kind == ServerKind::SourceKit
            || matches!(
                report,
                DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(_))
            )
        {
            let drained = self.drain_events_inner(usize::MAX, true);
            self.pending_diagnostic_observations
                .extend(drained.accepted_snapshots);
        }
    }

    /// Validate successful pulls under the same manager lock that reads their
    /// diagnostics. A language server that exited or was replaced may no
    /// longer hold a diagnostic report for this file.
    pub fn revalidate_file_pulls(&self, file: &Path, results: &mut [PullFileResult]) {
        let file = normalize_lookup_path(file);
        for result in results {
            let key = &result.server_key;
            if matches!(
                result.outcome,
                PullFileOutcome::Full { .. } | PullFileOutcome::Unchanged
            ) && (result.watched_epoch.is_none()
                || result.watched_epoch != self.watched_epoch(key)
                || !self
                    .diagnostics
                    .report_for_server_file(key, &file)
                    .is_some_and(|entry| {
                        self.report_matches_current_content(key, &file, entry)
                            && (entry.from_document_pull
                                || (!entry.from_receive_order
                                    && self
                                        .documents
                                        .get(key)
                                        .and_then(|store| store.version(&file))
                                        .is_some_and(|open| entry.version == Some(open))))
                    }))
            {
                result.outcome = failed("document_changed_while_pulling");
            }
        }
    }

    pub(super) fn begin_recovering_file_pulls(
        &mut self,
        path: &DocumentPath,
        keys: &[ServerKey],
        deadline: Option<Instant>,
    ) -> Result<Vec<DocumentPull>, LspError> {
        let file = &path.canonical;
        self.apply_ingress_overflows();
        Ok(keys
            .iter()
            .map(|key| {
                let result = self
                    .resync_drifted_document(file, std::slice::from_ref(key))
                    .and_then(|()| {
                        self.open_selected_document_for_servers(path, std::slice::from_ref(key))
                    })
                    .and_then(|opened| self.document_uri(key, file).map(|uri| (opened, uri)));
                let (opened, uri) = match result {
                    Ok(opened) => opened,
                    Err(error) => {
                        return DocumentPull {
                            key: key.clone(),
                            canonical_path: file.clone(),
                            document_version: None,
                            document_snapshot: None,
                            watched_epoch: None,
                            previous_report: None,
                            opened_for_pull: None,
                            state: DocumentPullState::Done(failed(error.to_string())),
                        }
                    }
                };
                let mut pull = self.begin_open_document_pull(key.clone(), file, &uri, deadline);
                if !opened.is_empty() && !matches!(pull.state, DocumentPullState::Done(_)) {
                    pull.opened_for_pull = self
                        .clients
                        .get(key)
                        .map(|client| client.instance)
                        .zip(pull.document_version);
                }
                pull
            })
            .collect())
    }

    pub(super) fn begin_open_document_pull(
        &mut self,
        key: ServerKey,
        canonical_path: &Path,
        uri: &lsp_types::Uri,
        deadline: Option<Instant>,
    ) -> DocumentPull {
        self.deliver_pending_watched_backlog();
        let canonical_path = canonical_path.to_path_buf();
        self.background_pull_pending
            .remove(&(key.clone(), canonical_path.clone()));
        let document_snapshot = self
            .documents
            .get(&key)
            .and_then(|store| store.entry(&canonical_path))
            .map(|entry| entry.synchronized_text());
        let mut pull = DocumentPull {
            document_version: document_snapshot.map(|snapshot| snapshot.version),
            document_snapshot,
            watched_epoch: self.watched_epoch(&key),
            previous_report: self
                .diagnostics
                .entries_for_file(&canonical_path)
                .into_iter()
                .find(|(stored, entry)| {
                    **stored == key
                        && entry.from_document_pull
                        && (entry.result_id.is_some() || entry.provider_results.is_some())
                        // An unchanged result can reuse the old rows only for
                        // the bytes they covered. Ask for a full report after
                        // a text change rather than trusting a cached result ID.
                        && entry.content_hash.is_some()
                        && entry.content_hash
                            == document_snapshot.and_then(|snapshot| snapshot.content_hash)
                })
                .map(|(_, entry)| entry.clone()),
            key,
            canonical_path,
            opened_for_pull: None,
            state: DocumentPullState::Done(PullFileOutcome::PullNotSupported),
        };
        if self.starting.contains_key(&pull.key) {
            pull.state = DocumentPullState::Replied(Err(LspError::ServerNotReady(
                START_IN_PROGRESS_REASON.into(),
            )));
            return pull;
        }
        if let Some(client) = self.clients.get_mut(&pull.key) {
            let requests = client.start_registered_document_pulls(
                &pull.canonical_path,
                uri,
                pull.previous_report
                    .as_ref()
                    .and_then(|entry| entry.provider_results.as_ref()),
            );
            if !requests.is_empty() {
                for (id, request) in &requests {
                    slog_info!(
                        "lsp_protocol server={} root={} instance={:?} method=textDocument/diagnostic event={} file={} document_version={:?} provider_generation={}",
                        pull.key.kind.id_str(),
                        pull.key.root.display(),
                        client.instance,
                        if request.is_ok() { "sent" } else { "send-failed" },
                        pull.canonical_path.display(),
                        pull.document_version,
                        id,
                    );
                }
                let wait_until = request_deadline(deadline, Self::PULL_FILE_TIMEOUT);
                pull.state = DocumentPullState::Registered(RegisteredPulls::new(
                    client.instance,
                    requests,
                    wait_until,
                ));
                return pull;
            }
        }
        let supports_pull = self
            .clients
            .get(&pull.key)
            .and_then(|c| c.diagnostic_capabilities_for_file(&pull.canonical_path))
            .is_some_and(|caps| caps.pull_diagnostics);
        if !supports_pull {
            self.ensure_document_reopen_barrier(&pull.key, &pull.canonical_path);
            return pull;
        }

        // Look up previous resultId for incremental requests.
        let previous_result_id = pull
            .previous_report
            .as_ref()
            .and_then(|entry| entry.result_id.clone());
        let identifier = self
            .clients
            .get(&pull.key)
            .and_then(|c| c.diagnostic_capabilities_for_file(&pull.canonical_path))
            .and_then(|caps| caps.identifier.clone());
        let params = AftDocumentDiagnosticParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: uri.clone() },
            identifier,
            previous_result_id,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        // Capped below the global request timeout so a stalled pull server
        // cannot consume the entire inspect or post-edit budget.
        let timeout = deadline
            .map(|deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Self::PULL_FILE_TIMEOUT)
            })
            .unwrap_or(Self::PULL_FILE_TIMEOUT);
        slog_info!(
            "lsp_protocol server={} root={} method=textDocument/diagnostic event=sent file={} document_version={}",
            pull.key.kind.id_str(),
            pull.key.root.display(),
            pull.canonical_path.display(),
            pull.document_version
                .map(|version| version.to_string())
                .unwrap_or_else(|| "none".to_string())
        );
        let started = match self.clients.get_mut(&pull.key) {
            Some(client) => client.start_document_diagnostic_request(params),
            None => Err(LspError::ServerNotReady("server not found".into())),
        };
        pull.state = match started {
            Ok((request, used_previous)) => {
                if !used_previous {
                    pull.previous_report = None;
                }
                DocumentPullState::InFlight {
                    request,
                    wait_until: Instant::now() + timeout,
                }
            }
            Err(err) => DocumentPullState::Replied(Err(err)),
        };
        pull
    }

    pub(super) fn invalidate_changed_providers(&mut self, key: &ServerKey) {
        if let Some(client) = self.clients.get(key) {
            if !client.uses_document_pull(None) {
                self.diagnostics.invalidate_document_pulls(key);
            } else {
                self.diagnostics
                    .invalidate_changed_provider_results(key, |file| {
                        client.registered_document_provider_generations(file)
                    });
            }
        }
    }

    pub(super) fn finish_registered_document_pulls(
        &mut self,
        key: &ServerKey,
        file: &Path,
        document: Option<SynchronizedText>,
        previous: Option<&DiagnosticEntry>,
        watched_epoch: Option<(ServerInstanceId, u64)>,
        pulls: RegisteredPulls,
    ) -> PullFileOutcome {
        // Apply queued pushes first. They must not overwrite a complete pull
        // for the same open document just because they arrived earlier.
        let drained = self.drain_events_inner(usize::MAX, true);
        self.pending_diagnostic_observations
            .extend(drained.accepted_snapshots);
        let Some(client) = self
            .clients
            .get(key)
            .filter(|client| client.instance == pulls.instance && !client.watched_stale())
        else {
            return failed("document_changed_while_pulling");
        };
        if self.watched_epoch(key) != watched_epoch
            || self
                .documents
                .get(key)
                .and_then(|store| store.entry(file))
                .map(|entry| entry.synchronized_text())
                != document
            || document.and_then(|stamp| stamp.content_hash) != file_content_hash(file)
        {
            return failed("document_changed_while_pulling");
        }
        let generations = client.registered_document_provider_generations(file);
        if !generations
            .iter()
            .eq(pulls.pulls.iter().map(|(generation, _)| generation))
        {
            // Another pull may already have stored a report from the providers
            // registered now. This reply from replaced providers must not
            // withdraw it: no later event would ask for the report again.
            let current_report_stored = self
                .diagnostics
                .report_for_server_file(key, file)
                .and_then(|entry| entry.provider_results.as_ref())
                .is_some_and(|results| {
                    results.instance == pulls.instance
                        && generations
                            .iter()
                            .eq(results.stamps.iter().map(|stamp| &stamp.generation))
                });
            if !current_report_stored {
                self.diagnostics.mark_stale_for_server_file(key, file);
            }
            return failed("document_diagnostics_not_registered");
        }
        let previous = previous
            .zip(previous.and_then(|p| p.provider_results.as_ref()))
            .filter(|(_, results)| results.instance == pulls.instance);
        let provisional = client.diagnostics_are_provisional() && !client.uses_analysis_progress();
        let mut items = Vec::new();
        let mut stamps = Vec::new();
        let mut unchanged = true;
        for (generation, pull) in pulls.pulls {
            let ProviderPull::Replied(reply) = pull else {
                unreachable!("pull was waited")
            };
            let report = reply
                .and_then(|value| decode_document_diagnostic_report(value).map_err(Into::into));
            let start = items.len();
            let result_id = match report {
                Ok(DocumentDiagnosticReportResult::Report(DocumentDiagnosticReport::Full(
                    report,
                ))) => {
                    unchanged = false;
                    let full = report.full_document_diagnostic_report;
                    if has_pyright_checker_failure(&key.kind, &full.items) {
                        self.diagnostics.record_failed_check(key, file);
                        return failed(self.checker_crash_reason(key, file));
                    }
                    items.extend(from_lsp_diagnostics(
                        file.to_path_buf(),
                        full.items,
                        &key.kind,
                    ));
                    full.result_id
                }
                Ok(DocumentDiagnosticReportResult::Report(
                    DocumentDiagnosticReport::Unchanged(report),
                )) => {
                    let Some(saved) = previous.and_then(|(entry, results)| {
                        results
                            .stamps
                            .iter()
                            .find(|stamp| {
                                stamp.generation == generation && stamp.result_id.is_some()
                            })
                            .and_then(|stamp| entry.diagnostics.get(stamp.items.clone()))
                    }) else {
                        self.diagnostics.mark_stale_for_server_file(key, file);
                        return failed("no_cache_for_unchanged");
                    };
                    items.extend_from_slice(saved);
                    Some(report.unchanged_document_diagnostic_report.result_id)
                }
                Ok(DocumentDiagnosticReportResult::Partial(_)) => {
                    self.diagnostics.mark_stale_for_server_file(key, file);
                    return PullFileOutcome::PartialNotSupported;
                }
                Err(err) => {
                    self.diagnostics.mark_stale_for_server_file(key, file);
                    return self.cache_post_initialize_exit(key, &err).map_or_else(
                        || failed(err.to_string()),
                        |result| failed(server_attempt_result_reason(&result)),
                    );
                }
            };
            stamps.push(ProviderStamp {
                generation,
                result_id,
                items: start..items.len(),
            });
        }
        let diagnostic_count = items.len();
        let document_version = document.map(|entry| entry.version);
        self.diagnostics.publish_provider_results(
            key.clone(),
            file.to_path_buf(),
            items,
            document_version,
            provisional,
            ProviderResults {
                instance: pulls.instance,
                stamps,
            },
        );
        self.note_document_pull_completed(key, file);
        self.certify_report_content(key, file, document_version);
        if unchanged {
            PullFileOutcome::Unchanged
        } else {
            PullFileOutcome::Full { diagnostic_count }
        }
    }
}

fn failed(reason: impl Into<String>) -> PullFileOutcome {
    PullFileOutcome::RequestFailed {
        reason: reason.into(),
    }
}
