use super::*;

#[doc(hidden)]
#[derive(Default)]
pub struct PostEditNotification {
    pub versions: Vec<(ServerKey, i32)>,
    pub reused_content: HashMap<ServerKey, [u8; 32]>,
    pub superseded: Vec<ServerKey>,
    pub sync_error: Option<LspError>,
}

pub(super) fn reused_content_matches(
    reused: &HashMap<ServerKey, [u8; 32]>,
    key: &ServerKey,
    entry: &DiagnosticEntry,
) -> bool {
    reused
        .get(key)
        .is_none_or(|hash| entry.content_hash.as_ref() == Some(hash))
}

impl LspManager {
    /// Like `notify_file_changed`, but returns the target document version
    /// per server so the post-edit waiter can match `publishDiagnostics`
    /// against the exact version that this notification carried.
    ///
    /// A server still starting may reserve a version for the text it will open.
    /// That reservation is not evidence of analysis; diagnostics need a version proof.
    pub fn notify_file_changed_versioned(
        &mut self,
        file_path: &Path,
        content: &str,
        config: &Config,
    ) -> Result<Vec<(ServerKey, i32)>, LspError> {
        self.notify_captured_file_change(file_path, content, config, Instant::now(), true)
    }

    /// Notify only already-live servers and retain the document versions that
    /// prove a subsequent diagnostics report belongs to this post-edit wait.
    pub fn notify_file_changed_if_running_versioned(
        &mut self,
        file_path: &Path,
        content: &str,
        config: &Config,
    ) -> Result<Vec<(ServerKey, i32)>, LspError> {
        self.notify_captured_file_change(file_path, content, config, Instant::now(), false)
    }

    /// Carry the text capture time through selection and notification, which
    /// may finish after another caller has captured different text.
    #[doc(hidden)]
    pub fn notify_captured_file_change(
        &mut self,
        file_path: &Path,
        content: &str,
        config: &Config,
        captured_at: Instant,
        start_servers: bool,
    ) -> Result<Vec<(ServerKey, i32)>, LspError> {
        let path = DocumentPath::new(file_path, config)?;
        let server_keys = self.open_alias_keys(&path.canonical);
        let server_keys = if !server_keys.is_empty() {
            server_keys
        } else if start_servers {
            self.document_notification_servers(path.selected(), config)
        } else {
            self.running_server_keys_for_file(path.selected(), config)
        };
        let mut versions = Vec::with_capacity(server_keys.len());
        self.send_captured_file_change(path, content, server_keys, captured_at, &mut versions)?;
        Ok(versions)
    }

    /// Notify the edit without overwriting newer text already sent to a server.
    /// An acknowledged sync of identical text can supply the target version.
    #[doc(hidden)]
    pub fn notify_post_edit_versioned(
        &mut self,
        file_path: &Path,
        content: &str,
        config: &Config,
        captured_at: Instant,
    ) -> Result<PostEditNotification, LspError> {
        let path = DocumentPath::new(file_path, config)?;
        let canonical_path = &path.canonical;
        let mut server_keys = self.open_alias_keys(canonical_path);
        if server_keys.is_empty() {
            server_keys = self.document_notification_servers(path.selected(), config);
        }
        let mut notification = PostEditNotification::default();
        let mut send_to = Vec::new();
        let mut captured_hash = None;
        for key in server_keys {
            let current = self
                .documents
                .get(&key)
                .and_then(|store| store.entry(canonical_path));
            if let Some(newer) = current.filter(|entry| {
                entry
                    .last_synced_capture_at
                    .is_some_and(|other_capture| other_capture > captured_at)
            }) {
                let hash = *captured_hash
                    .get_or_insert_with(|| *blake3::hash(content.as_bytes()).as_bytes());
                if newer.sync_order.is_some() && newer.content_hash == Some(hash) {
                    notification.versions.push((key.clone(), newer.version));
                    notification.reused_content.insert(key, hash);
                } else {
                    notification.superseded.push(key);
                }
            } else {
                send_to.push(key);
            }
        }
        notification.sync_error = self
            .send_captured_file_change(
                path,
                content,
                send_to,
                captured_at,
                &mut notification.versions,
            )
            .err();
        Ok(notification)
    }

    fn document_notification_servers(
        &mut self,
        canonical_path: &Path,
        config: &Config,
    ) -> Vec<ServerKey> {
        self.ensure_server_for_file_detailed(canonical_path, config)
            .attempts
            .into_iter()
            .filter_map(|attempt| match attempt.result {
                ServerAttemptResult::Ok { server_key }
                | ServerAttemptResult::InProgress { server_key } => Some(server_key),
                _ => None,
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn notify_file_changed_for_server_keys(
        &mut self,
        canonical_path: PathBuf,
        content: &str,
        server_keys: Vec<ServerKey>,
    ) -> Result<Vec<(ServerKey, i32)>, LspError> {
        self.notify_captured_file_change_for_keys(
            canonical_path,
            content,
            server_keys,
            Instant::now(),
        )
    }

    pub(super) fn notify_captured_file_change_for_keys(
        &mut self,
        canonical_path: PathBuf,
        content: &str,
        server_keys: Vec<ServerKey>,
        captured_at: Instant,
    ) -> Result<Vec<(ServerKey, i32)>, LspError> {
        let mut versions = Vec::with_capacity(server_keys.len());
        self.send_captured_file_change(
            DocumentPath::canonical_only(canonical_path),
            content,
            server_keys,
            captured_at,
            &mut versions,
        )?;
        Ok(versions)
    }

    fn send_captured_file_change(
        &mut self,
        path: DocumentPath,
        content: &str,
        server_keys: Vec<ServerKey>,
        captured_at: Instant,
        versions: &mut Vec<(ServerKey, i32)>,
    ) -> Result<(), LspError> {
        if server_keys.is_empty() {
            return Ok(());
        }
        let canonical_path = &path.canonical;
        self.end_inspect_close_exception_on_reopen(canonical_path);

        let mut first_error = None;
        // Read once for every server's store (see `ensure_file_open`).
        let disk = DiskSnapshot::for_content(&canonical_path, content, captured_at);

        for key in server_keys {
            if self.starting.contains_key(&key) {
                match self.queue_startup_notification(&key, &path) {
                    Ok(version) => versions.push((key, version)),
                    Err(err) => {
                        first_error.get_or_insert(err);
                    }
                }
                continue;
            }
            // Both pushed and pulled reports lose authority before text sync.
            self.invalidate_diagnostic_content(&key, &canonical_path);
            let current_version = self
                .documents
                .get(&key)
                .and_then(|store| store.version(&canonical_path));

            if let Some(version) = current_version {
                let uri = self.document_uri(&key, canonical_path)?;
                let next_version = version + 1;
                let mut sync_order = None;
                if let Some(client) = self.clients.get_mut(&key) {
                    let send = client.send_full_did_change_ordered(&uri, next_version, content)
                    // AFT has written this content to disk: tell the server
                    // it was saved. rust-analyzer re-runs `cargo check` only
                    // on `didSave`, so without it the compiler errors it
                    // reports keep describing the file before the edit.
                        .and_then(|order| send_did_save(client, &uri, content).map(|()| order));
                    sync_order = send.as_ref().ok().copied();
                    if let Err(err) = send {
                        if let Some(store) = self.documents.get_mut(&key) {
                            store.bump_version_with(&canonical_path, &DiskSnapshot::default());
                        }
                        first_error.get_or_insert(err);
                        continue;
                    }
                }
                if let Some(store) = self.documents.get_mut(&key) {
                    store.bump_version_with(
                        &canonical_path,
                        &disk.clone().with_sync_order(sync_order),
                    );
                }
                self.note_document_sync_for_diagnostics(&key, &canonical_path);
                self.queue_background_document_pull(&key, &canonical_path);
                versions.push((key, next_version));
                continue;
            }

            let uri = path.selection_uri()?;
            if let Err(err) = self.release_document_uri(&key, &path, &uri) {
                first_error.get_or_insert(err);
                continue;
            }
            let version = self
                .documents
                .get(&key)
                .map_or(FIRST_VERSION, DocumentStore::next_open_version);
            let language_id = language_id_for_path(path.selected(), Some(content)).to_string();
            let mut sync_order = None;
            if let Some(client) = self.clients.get_mut(&key) {
                let send = client.send_notification_ordered::<DidOpenTextDocument>(
                    DidOpenTextDocumentParams {
                        text_document: TextDocumentItem::new(
                            uri.clone(),
                            language_id.clone(),
                            version,
                            content.to_string(),
                        ),
                    },
                );
                sync_order = send.as_ref().ok().copied();
                if let Err(err) = send {
                    if matches!(err, LspError::Timeout(_)) {
                        let store = self.documents.entry(key.clone()).or_default();
                        store.open_with(canonical_path.clone(), &DiskSnapshot::default());
                        if path.alias.is_some() {
                            store.remember_alias(canonical_path, &uri);
                        }
                    }
                    first_error.get_or_insert(err);
                    continue;
                }
                log_did_open_sent(&key, &canonical_path, &language_id, version);
                // The content was just written to disk: tell the server it
                // was saved, so rust-analyzer re-runs `cargo check`.
                if let Err(err) = send_did_save(client, &uri, content) {
                    let store = self.documents.entry(key.clone()).or_default();
                    store.open_with(canonical_path.clone(), &DiskSnapshot::default());
                    if path.alias.is_some() {
                        store.remember_alias(canonical_path, &uri);
                    }
                    first_error.get_or_insert(err);
                    continue;
                }
            }
            let store = self.documents.entry(key.clone()).or_default();
            store.open_with(
                canonical_path.clone(),
                &disk.clone().with_sync_order(sync_order),
            );
            if path.alias.is_some() {
                store.remember_alias(canonical_path, &uri);
            }
            self.note_document_sync_for_diagnostics(&key, &canonical_path);
            self.queue_background_document_pull(&key, &canonical_path);
            versions.push((key, version));
        }

        first_error.map_or(Ok(()), Err)
    }
}
