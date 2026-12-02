use super::*;
use crate::lsp::client::RustCheckRetryTarget;

impl LspManager {
    pub(crate) fn is_compiler_only_merge_input(
        &self,
        key: &ServerKey,
        row: &StoredDiagnostic,
    ) -> bool {
        let pair = (key.clone(), row.file.clone());
        let native = self.diagnostics.latest_pull_for_rust.get(&pair);
        if native.is_none()
            && self
                .diagnostics
                .report_for_server_file(key, &row.file)
                .is_some_and(|entry| entry.from_document_pull)
        {
            // A new native pull may not yet be merged. Do not treat any of
            // its rows as compiler-only based on a preceding push.
            return false;
        }
        self.diagnostics
            .latest_push_for_pull_servers
            .get(&pair)
            .is_some_and(|pushed| pushed.contains(row))
            && native.is_none_or(|pulled| !pulled.contains(row))
    }

    pub(crate) fn has_current_native_rust_report(&self, key: &ServerKey, file: &Path) -> bool {
        self.has_client(key)
            && !self.server_is_warming(key)
            && self.has_diagnostic_report_for_server_file(key, file)
            && (!self.server_supports_pull_for_file(key, file)
                || self
                    .diagnostics
                    .latest_pull_for_rust
                    .contains_key(&(key.clone(), file.to_path_buf()))
                || self
                    .diagnostics
                    .report_for_server_file(key, file)
                    .is_some_and(|entry| entry.from_document_pull))
    }

    /// Ask again when a check did not report by its deadline, so a new caller
    /// can wait for it rather than returning unknown at once. When only
    /// package checks are enabled, rust-analyzer needs a document URI.
    pub fn rearm_unreported_rust_check(&mut self, server_key: &ServerKey) {
        let Some(client) = self.clients.get_mut(server_key) else {
            return;
        };
        let documents = &self.documents;
        let open_rust_document = || {
            documents
                .get(server_key)?
                .open_documents()
                .into_iter()
                .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
                .filter(|path| path.is_file())
                .min()
                .and_then(|path| uri_for_path(path).ok())
        };
        if let Some(target) = client.rearm_unreported_rust_check(Instant::now(), open_rust_document)
        {
            let text_document = match target {
                RustCheckRetryTarget::Workspace => None,
                RustCheckRetryTarget::Document(uri) => Some(TextDocumentIdentifier::new(uri)),
            };
            let sent = client.send_notification::<RustAnalyzerRunFlycheck>(
                serde_json::json!({ "textDocument": text_document }),
            );
            match sent {
                Ok(()) => slog_info!(
                    "lsp_protocol server=rust root={} method=rust-analyzer/runFlycheck event=sent",
                    server_key.root.display()
                ),
                Err(error) => {
                    crate::slog_warn!("rust-analyzer/runFlycheck failed: {error}")
                }
            }
        }
        self.send_due_rust_saves();
    }

    #[doc(hidden)]
    pub fn recheck_unproven_rust_file(&mut self, key: &ServerKey, file: &Path) -> bool {
        let lookup = (key.clone(), normalize_lookup_path(file));
        let Some(hash) = self
            .documents
            .get(key)
            .and_then(|store| store.entry(&lookup.1))
            .and_then(|document| document.content_hash)
        else {
            return false;
        };
        let Some(already_requested) = self.unproven_rust_compiler_reports.get_mut(&lookup) else {
            return false;
        };
        // A temporary close and reopen advances the wire version even when
        // the same file contents still need the result of the same check.
        if *already_requested == Some(hash) {
            return false;
        }
        *already_requested = Some(hash);
        if !self.request_rust_check(key, &lookup.1) {
            return false;
        }
        if let Some(client) = self.clients.get_mut(key) {
            client.make_rust_save_one_shot();
        }
        true
    }

    /// Whether rust-analyzer's latest `cargo check` push for `file` carried
    /// compiler diagnostics that could not be matched to known file content
    /// (see `unproven_rust_compiler_reports`). A pulled report for the file
    /// then lacks those rows and cannot stand for its compiler result.
    #[doc(hidden)]
    pub fn rust_compiler_report_unproven(&self, server_key: &ServerKey, file_path: &Path) -> bool {
        self.unproven_rust_compiler_reports
            .contains_key(&(server_key.clone(), normalize_lookup_path(file_path)))
    }

    /// Ask rust-analyzer for a new `cargo check` by telling it that `file`,
    /// a document open in it, was saved. The check publishes its results for
    /// open documents with their versions, which AFT can match to their
    /// content. Until the check begins, [`Self::rust_check_state`] reports
    /// it as running. Returns whether the save was sent.
    pub(crate) fn request_rust_check(&mut self, server_key: &ServerKey, file_path: &Path) -> bool {
        let Ok(content) = read_file_content(file_path) else {
            return false;
        };
        let Ok(uri) = uri_for_path(file_path) else {
            return false;
        };
        let Some(client) = self.clients.get_mut(server_key) else {
            return false;
        };
        if client.save_notification().is_none() {
            return false;
        }
        match send_did_save(client, &uri, &content) {
            Ok(()) => true,
            Err(error) => {
                crate::slog_warn!("didSave for {} failed: {error}", uri.as_str());
                false
            }
        }
    }
}
