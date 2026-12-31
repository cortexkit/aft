use super::*;

/// Disk identity and, only when needed, the name a server recognizes as source.
pub(super) struct DocumentPath {
    pub(super) canonical: PathBuf,
    pub(super) alias: Option<PathBuf>,
}

impl DocumentPath {
    pub(super) fn new(file: &Path, config: &Config) -> Result<Self, LspError> {
        let canonical = canonicalize_for_lsp(file)?;
        // Keep the link's basename only when the target would pick the wrong
        // language. The server still knows the workspace by its real directory.
        let alias = if file.is_symlink()
            && (language_id_for_path(file, None) != language_id_for_path(&canonical, None)
                || servers_for_file(&canonical, config).is_empty())
        {
            document_entry_path(file)
        } else {
            None
        };
        Ok(Self { canonical, alias })
    }

    pub(super) fn selected(&self) -> &Path {
        self.alias.as_deref().unwrap_or(&self.canonical)
    }

    pub(super) fn canonical_only(canonical: PathBuf) -> Self {
        Self {
            canonical,
            alias: None,
        }
    }

    pub(super) fn selection_uri(&self) -> Result<lsp_types::Uri, LspError> {
        uri_for_path(self.selected())
    }
}

/// Canonicalize a document's directory but keep its entry name, even if the
/// entry is a link or has already been removed.
pub(super) fn document_entry_path(file: &Path) -> Option<PathBuf> {
    let parent = file
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    Some(
        canonicalize_for_lsp(parent.unwrap_or_else(|| Path::new(".")))
            .ok()?
            .join(file.file_name()?),
    )
}

impl LspManager {
    /// Open a document in the given running servers so they analyze it and
    /// publish its diagnostics. Unlike [`Self::ensure_file_open`] this never
    /// starts a server: a scoped inspect has already started exactly the
    /// servers its scope needs, and must not spawn others from inside a file
    /// loop. Servers that are not running, or already have the document open,
    /// are skipped. Returns the servers that received `didOpen` in this call.
    pub(crate) fn open_document_for_servers(
        &mut self,
        file_path: &Path,
        server_keys: &[ServerKey],
    ) -> Result<Vec<ServerKey>, LspError> {
        let path = DocumentPath::canonical_only(canonicalize_for_lsp(file_path)?);
        self.open_selected_document_for_servers(&path, server_keys)
    }

    pub(super) fn open_selected_document_for_servers(
        &mut self,
        path: &DocumentPath,
        server_keys: &[ServerKey],
    ) -> Result<Vec<ServerKey>, LspError> {
        let canonical_path = &path.canonical;
        let targets = server_keys
            .iter()
            .filter(|key| self.clients.contains_key(*key))
            .filter(|key| {
                !self
                    .documents
                    .get(*key)
                    .is_some_and(|store| store.is_open(&canonical_path))
            })
            .cloned()
            .collect::<Vec<_>>();
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let uri = path.selection_uri()?;
        let captured_at = Instant::now();
        let content = read_file_content(&canonical_path).map_err(LspError::Io)?;
        let language_id = language_id_for_path(path.selected(), Some(&content)).to_string();
        let mut opened = Vec::with_capacity(targets.len());
        for key in targets {
            if let Err(err) = self.release_document_uri(&key, path, &uri) {
                let _ = self.close_inspect_documents(&canonical_path, &opened);
                return Err(err);
            }
            self.invalidate_diagnostic_content_for_open(&key, &canonical_path, &content);
            let version = self
                .documents
                .get(&key)
                .map_or(FIRST_VERSION, DocumentStore::next_open_version);
            let Some(client) = self.clients.get_mut(&key) else {
                continue;
            };
            let sent = client.send_notification_ordered::<DidOpenTextDocument>(
                DidOpenTextDocumentParams {
                    text_document: TextDocumentItem::new(
                        uri.clone(),
                        language_id.clone(),
                        version,
                        content.clone(),
                    ),
                },
            );
            let sync_order = sent.as_ref().ok().copied();
            if let Err(err) = sent {
                // Leave no half-opened set behind: the caller only closes what
                // this call reports as opened.
                let _ = self.close_inspect_documents(&canonical_path, &opened);
                return Err(err);
            }
            log_did_open_sent(&key, &canonical_path, &language_id, version);
            let store = self.documents.entry(key.clone()).or_default();
            store.open_with(
                canonical_path.clone(),
                &DiskSnapshot::for_content(&canonical_path, &content, captured_at)
                    .with_sync_order(sync_order),
            );
            if path.alias.is_some() {
                store.remember_alias(canonical_path, &uri);
            }
            self.track_reopened_document(&key, &canonical_path);
            self.reopen_inspect_closed_document(&key, &canonical_path);
            opened.push(key);
        }
        Ok(opened)
    }

    pub(super) fn open_alias_keys(&self, canonical: &Path) -> Vec<ServerKey> {
        let mut keys = self
            .documents
            .iter()
            .filter_map(|(key, store)| {
                (store.alias_uri(canonical).is_some() && self.clients.contains_key(key))
                    .then(|| key.clone())
            })
            .collect::<Vec<_>>();
        keys.sort_by(server_key_sort);
        keys
    }

    /// Servers already serving this file under a link whose name identifies the language.
    #[doc(hidden)]
    pub fn open_document_alias_servers(&self, file: &Path) -> Vec<ServerKey> {
        canonicalize_for_lsp(file).map_or_else(|_| Vec::new(), |path| self.open_alias_keys(&path))
    }

    pub(super) fn document_uri(
        &self,
        key: &ServerKey,
        canonical: &Path,
    ) -> Result<lsp_types::Uri, LspError> {
        self.documents
            .get(key)
            .and_then(|store| store.alias_uri(canonical))
            .cloned()
            .map_or_else(|| uri_for_path(canonical), Ok)
    }

    /// [`Self::release_document_uri`] for the address a file is about to be
    /// opened under. When that fails, the documents of the file that `opened`
    /// names are closed again.
    pub(super) fn claim_document_uri(
        &mut self,
        key: &ServerKey,
        path: &DocumentPath,
        opened: &[ServerKey],
    ) -> Result<lsp_types::Uri, LspError> {
        let uri = path.selection_uri()?;
        if let Err(err) = self.release_document_uri(key, path, &uri) {
            let _ = self.close_file_for_servers(&path.canonical, opened);
            return Err(err);
        }
        Ok(uri)
    }

    /// Close another file's document that the server still has under `uri`.
    /// A link that now leads elsewhere, or that a file replaced or was replaced
    /// by, gives one name to two files in turn. A server may have only one open
    /// document per name.
    pub(super) fn release_document_uri(
        &mut self,
        key: &ServerKey,
        path: &DocumentPath,
        uri: &lsp_types::Uri,
    ) -> Result<(), LspError> {
        let Some(store) = self.documents.get(key) else {
            return Ok(());
        };
        let linked = store.canonical_for_alias(uri).map(Path::to_path_buf);
        // Not `uri_to_path`: it follows the link to the new file.
        let name = path.selected();
        let plain = store.alias_uri(name).is_none().then(|| name.to_path_buf());
        for previous in [linked, plain].into_iter().flatten() {
            if previous != path.canonical {
                self.close_replaced_document(key, &previous, &path.canonical)?;
            }
        }
        Ok(())
    }

    pub(super) fn diagnostic_path(&self, key: &ServerKey, uri: &lsp_types::Uri) -> Option<PathBuf> {
        self.documents
            .get(key)
            .and_then(|store| store.canonical_for_alias(uri))
            .map(Path::to_path_buf)
            .or_else(|| uri_to_path(uri))
    }
}

/// Start the servers for `file_path` without the manager lock (see
/// [`ensure_server_for_file_detailed_unlocked`]), for a caller that then
/// notifies or pulls under the lock. An unreadable path starts nothing.
pub fn start_servers_for_file_unlocked<G>(lock: impl Fn() -> G, file_path: &Path, config: &Config)
where
    G: std::ops::DerefMut<Target = LspManager>,
{
    if let Ok(path) = DocumentPath::new(file_path, config) {
        ensure_server_for_file_detailed_unlocked(lock, path.selected(), config);
    }
}

/// The servers that would serve `file_path`, found without the manager lock
/// and without starting anything. A caller that could not reach the manager
/// in time reports these as pending rather than claiming nothing to wait for.
pub fn expected_server_keys_for_file(file_path: &Path, config: &Config) -> Vec<ServerKey> {
    let Ok(path) = DocumentPath::new(file_path, config) else {
        return Vec::new();
    };
    servers_for_file(path.selected(), config)
        .into_iter()
        .filter_map(|def| server_key_for_definition(&def, path.selected(), config))
        .collect()
}

/// [`LspManager::ensure_file_open`] with any server start run without the
/// manager lock (see [`ensure_server_for_file_detailed_unlocked`]). The
/// document is opened under the lock once its servers run.
pub fn ensure_file_open_unlocked<G>(
    lock: impl Fn() -> G,
    file_path: &Path,
    config: &Config,
) -> Result<EnsureFileOpenResult, LspError>
where
    G: std::ops::DerefMut<Target = LspManager>,
{
    let path = DocumentPath::new(file_path, config)?;
    for _ in 0..FILE_SERVER_RESTART_ATTEMPTS {
        let outcomes = ensure_server_for_file_detailed_unlocked(&lock, path.selected(), config);
        if outcomes
            .attempts
            .iter()
            .any(|attempt| matches!(attempt.result, ServerAttemptResult::InProgress { .. }))
        {
            return Err(LspError::ServerNotReady(START_IN_PROGRESS_REASON.into()));
        }
        let mut manager = lock();
        // An idle sweep can detach a server after startup resolves. Restart
        // outside the lock rather than returning an empty document-open result.
        if outcomes
            .successful
            .iter()
            .any(|key| !manager.clients.contains_key(key))
        {
            continue;
        }
        return manager.ensure_file_open(file_path, config);
    }
    Err(LspError::ServerNotReady(START_IN_PROGRESS_REASON.into()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn ordinary_file_and_folder_links_keep_canonical_uris() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let real = root.join("project");
        fs::create_dir(&real).unwrap();
        let source = real.join("real.ts");
        fs::write(&source, "export {};").unwrap();
        symlink(&source, real.join("app.ts")).unwrap();
        symlink(&real, root.join("linked-project")).unwrap();
        for spelling in [real.join("app.ts"), root.join("linked-project/real.ts")] {
            let path = DocumentPath::new(&spelling, &Config::default()).unwrap();
            assert_eq!(path.canonical, source);
            assert_eq!(
                path.selection_uri().unwrap(),
                uri_for_path(&source).unwrap()
            );
        }
        let target = real.join("3f2a");
        fs::write(&target, "export {};").unwrap();
        symlink(&target, real.join("typed.ts")).unwrap();
        let linked = root.join("linked-project/typed.ts");
        let path = DocumentPath::new(&linked, &Config::default()).unwrap();
        assert_eq!(path.canonical, target);
        assert_eq!(
            path.selection_uri().unwrap(),
            uri_for_path(&real.join("typed.ts")).unwrap()
        );
    }
}
