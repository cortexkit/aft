//! Interactive requests about one file, and for a rename also the text of the
//! documents that the server had when it got the request.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use lsp_types::request::Rename;
use lsp_types::{RenameParams, WorkspaceEdit};

use super::{canonicalize_for_lsp, ensure_file_open_unlocked, LspManager};
use crate::config::Config;
use crate::lsp::roots::ServerKey;
use crate::lsp::LspError;

/// Send an interactive request (hover, definition, references) to the
/// server that owns `file_path` and wait for its reply, restarting it if idle
/// reaping detached it after the caller's startup check.
///
/// The manager lock is held only to find the client and write the request.
/// The wait for the reply, up to eight seconds on a busy server, runs without
/// it: holding the lock there made every other manager user (the request
/// loop rendering the status bar for a sibling `read`, an edit's `didChange`)
/// wait for the slow server too. `lock` acquires the manager (for example
/// `|| ctx.lsp()`). `None` when no running client owns the file.
pub fn send_file_request_unlocked<R, G>(
    lock: impl Fn() -> G,
    file_path: &Path,
    config: &Config,
    params: R::Params,
) -> Option<Result<R::Result, LspError>>
where
    R: lsp_types::request::Request,
    R::Params: serde::Serialize,
    R::Result: serde::de::DeserializeOwned,
    G: std::ops::DerefMut<Target = LspManager>,
{
    send_observed::<R, G, ()>(lock, file_path, config, params, |_, _| ())
        .map(|sent| sent.map(|(reply, ())| reply))
}

/// Like [`send_file_request_unlocked`], for a rename. The reply gives positions
/// in the text the server had, so it comes with a record of that text.
pub fn send_rename_unlocked<G>(
    lock: impl Fn() -> G,
    file_path: &Path,
    config: &Config,
    params: RenameParams,
) -> Option<Result<(Option<WorkspaceEdit>, SentTexts), LspError>>
where
    G: std::ops::DerefMut<Target = LspManager>,
{
    send_observed::<Rename, G, SentTexts>(lock, file_path, config, params, SentTexts::of)
}

fn send_observed<R, G, T>(
    lock: impl Fn() -> G,
    file_path: &Path,
    config: &Config,
    params: R::Params,
    observe: impl FnOnce(&LspManager, &ServerKey) -> T,
) -> Option<Result<(R::Result, T), LspError>>
where
    R: lsp_types::request::Request,
    R::Params: serde::Serialize,
    R::Result: serde::de::DeserializeOwned,
    G: std::ops::DerefMut<Target = LspManager>,
{
    let (started, observed) = {
        let mut lsp = lock();
        if lsp.client_for_file(file_path, config).is_none() {
            drop(lsp);
            if let Err(err) = ensure_file_open_unlocked(&lock, file_path, config) {
                return Some(Err(err));
            }
            lsp = lock();
        }
        let key = lsp.server_key_for_file(file_path, config)?;
        if lsp.starting.contains_key(&key) {
            return None;
        }
        let observed = observe(&lsp, &key);
        let alias = canonicalize_for_lsp(file_path)
            .ok()
            .and_then(|path| lsp.documents.get(&key)?.alias_uri(&path).cloned());
        let client = lsp.clients.get_mut(&key)?;
        let started = if let Some(uri) = alias {
            serde_json::to_value(params)
                .map_err(LspError::from)
                .and_then(|mut params| {
                    if let Some(document) = params
                        .get_mut("textDocument")
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        document
                            .insert("uri".into(), serde_json::Value::String(uri.as_str().into()));
                    }
                    client.start_request_value(R::METHOD, params)
                })
        } else {
            client.start_request::<R>(params)
        };
        (started, observed)
    };
    Some(
        started
            .and_then(|request| request.wait(crate::lsp::client::INTERACTIVE_REQUEST_TIMEOUT))
            .and_then(|value| serde_json::from_value(value).map_err(Into::into))
            .map(|reply| (reply, observed)),
    )
}

/// What a server knew about the files' text when a request was sent.
#[derive(Debug)]
pub struct SentTexts {
    /// Version and content hash of each document open in the server.
    documents: HashMap<PathBuf, (i32, Option<[u8; 32]>)>,
    targets: HashMap<PathBuf, PathBuf>,
    sent_at: SystemTime,
}

impl SentTexts {
    fn of(lsp: &LspManager, key: &ServerKey) -> Self {
        let mut targets = HashMap::new();
        let documents = lsp.documents.get(key).map(|store| {
            store
                .open_documents()
                .into_iter()
                .filter_map(|path| {
                    let entry = store.entry(path)?;
                    // The document name is not necessarily the file whose text
                    // was sent. Decode it without resolving today's link.
                    let name = store
                        .alias_uri(path)
                        .and_then(super::super::position::uri_named_path)
                        .unwrap_or_else(|| path.clone());
                    targets.insert(crate::path_identity::normalize_path(&name), path.clone());
                    Some((path.clone(), (entry.version, entry.content_hash)))
                })
                .collect()
        });
        Self {
            documents: documents.unwrap_or_default(),
            targets,
            sent_at: SystemTime::now(),
        }
    }

    /// For edits that no server computed, which count as computed now.
    #[doc(hidden)]
    pub fn from_disk_now() -> Self {
        Self {
            documents: HashMap::new(),
            targets: HashMap::new(),
            sent_at: SystemTime::now(),
        }
    }

    /// An unopened URI has no stored target; its text is checked separately.
    pub fn has_target(&self, uri: &lsp_types::Uri, target: &Path) -> bool {
        super::super::position::uri_named_path(uri)
            .and_then(|name| {
                self.targets
                    .get(&crate::path_identity::normalize_path(&name))
            })
            .is_none_or(|sent| sent == &crate::path_identity::normalize_path(target))
    }

    /// Whether the reply's edits of `path` are for the text the server had.
    /// `version` is the one that the reply names. It says nothing about a file
    /// that isn't open in the server.
    pub fn has_version(&self, path: &Path, version: Option<i32>) -> bool {
        match (self.documents.get(path), version) {
            (Some((sent, _)), Some(version)) => *sent == version,
            _ => true,
        }
    }

    /// Whether `bytes`, the content of `path` now, are the text the server had.
    /// The server reads a file that isn't open in it from disk, when it likes.
    /// Such a file must not have been saved since the request.
    pub fn is_current(&self, path: &Path, bytes: &[u8]) -> bool {
        match self.documents.get(path) {
            Some((_, hash)) => *hash == Some(*blake3::hash(bytes).as_bytes()),
            None => !std::fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|saved| self.sent_at <= saved && saved <= SystemTime::now()),
        }
    }
}
