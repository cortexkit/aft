use super::{preflight::Preflight, rename_guard, Revision};
use base64::Engine as _;
use serde::Deserialize;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

const FETCH_FAILED: &str = "could not fetch the workflow file at the checked commit";
const MISMATCH: &str = "its content does not match its blob ID in the workflow directory listing";
// Base64 needs four bytes for three, and GitHub adds line breaks and metadata.
const MAX_BLOB_REPLY: u64 = 2 * rename_guard::MAX_WORKFLOW_BYTES;

/// Workflow file texts read during one approval check.
///
/// Every revision is still listed and audited. Only downloads are saved: a text
/// is reused where a directory listing names the blob ID that the text hashes to.
pub(super) struct Sources<'a> {
    reader: &'a Preflight,
    // Files read by path before their revision was listed.
    unlisted: RefCell<BTreeMap<String, Vec<(String, Rc<str>)>>>,
    listings: RefCell<BTreeMap<String, BTreeMap<String, String>>>,
    blobs: RefCell<BTreeMap<String, Rc<str>>>,
}

#[derive(Deserialize)]
struct Blob {
    sha: String,
    size: usize,
    encoding: String,
    content: String,
}

impl<'a> Sources<'a> {
    pub(super) fn new(reader: &'a Preflight) -> Self {
        Self {
            reader,
            unlisted: RefCell::default(),
            listings: RefCell::default(),
            blobs: RefCell::default(),
        }
    }

    pub(super) fn read(&self, revision: &Revision<'_>, name: &str) -> Result<Rc<str>, String> {
        let key = revision.key();
        let id = self
            .listings
            .borrow()
            .get(&key)
            .and_then(|files| files.get(name).cloned());
        if let Some(text) = id
            .as_ref()
            .and_then(|id| self.blobs.borrow().get(id).cloned())
        {
            return Ok(text);
        }
        let text: Rc<str> = self
            .reader
            .get(
                &revision.contents_path(name),
                &["-H", "Accept: application/vnd.github.raw+json"],
            )
            .map_err(|reason| format!("{FETCH_FAILED}: {reason}"))?
            .into();
        match id {
            Some(id) => self.accept(id, text.clone())?,
            None => self
                .unlisted
                .borrow_mut()
                .entry(key)
                .or_default()
                .push((name.to_owned(), text.clone())),
        }
        Ok(text)
    }

    /// Names every workflow file at `revision`.
    pub(super) fn list(&self, revision: &Revision<'_>) -> Result<BTreeSet<String>, String> {
        let key = revision.key();
        if let Some(files) = self.listings.borrow().get(&key) {
            return Ok(files.keys().cloned().collect());
        }
        let files = revision.workflows(self.reader)?;
        let names = files.keys().cloned().collect();
        // Without blob IDs nothing proves that two files are equal, so each
        // file is read again wherever it is used.
        let Some(files) = files
            .into_iter()
            .map(|(name, id)| Some((name, id?)))
            .collect::<Option<BTreeMap<_, _>>>()
        else {
            return Ok(names);
        };
        for (name, text) in self.unlisted.borrow_mut().remove(&key).unwrap_or_default() {
            if let Some(id) = files.get(&name) {
                self.accept(id.clone(), text)
                    .map_err(|reason| format!("workflow {name:?}: {reason}"))?;
            }
        }
        self.listings.borrow_mut().insert(key, files);
        Ok(names)
    }

    /// Reads the listed files whose text isn't known yet, several at a time.
    pub(super) fn prefetch(&self, revision: &Revision<'_>) -> Result<(), String> {
        let listings = self.listings.borrow();
        let Some(files) = listings.get(&revision.key()) else {
            return Ok(());
        };
        let missing: BTreeMap<&str, &str> = {
            let blobs = self.blobs.borrow();
            files
                .iter()
                .filter(|(_, id)| !blobs.contains_key(*id))
                .map(|(name, id)| (id.as_str(), name.as_str()))
                .collect()
        };
        let paths: Vec<_> = missing
            .keys()
            .map(|id| format!("repos/{}/git/blobs/{id}", revision.repository))
            .collect();
        let names: Vec<_> = missing.values().collect();
        let failed = |index: usize, reason: String| {
            format!("workflow {:?}: {FETCH_FAILED}: {reason}", names[index])
        };
        let replies = self
            .reader
            .get_many(&paths, MAX_BLOB_REPLY)
            .map_err(|(index, reason)| failed(index, reason))?;
        for (index, (id, reply)) in missing.keys().zip(replies).enumerate() {
            let text = decode(id, &reply).ok_or_else(|| {
                failed(index, format!("invalid GitHub reply for {}", paths[index]))
            })?;
            self.accept((*id).to_owned(), text.into())
                .map_err(|reason| format!("workflow {:?}: {reason}", names[index]))?;
        }
        Ok(())
    }

    // The only way into `blobs`. A text that hashes to a different ID must never
    // stand in for the listed file.
    fn accept(&self, id: String, text: Rc<str>) -> Result<(), String> {
        if !blob_id(text.as_bytes()).eq_ignore_ascii_case(&id) {
            return Err(format!("{FETCH_FAILED}: {MISMATCH}"));
        }
        self.blobs.borrow_mut().insert(id, text);
        Ok(())
    }
}

fn decode(id: &str, reply: &str) -> Option<String> {
    let blob: Blob = serde_json::from_str(reply).ok()?;
    if !blob.sha.eq_ignore_ascii_case(id)
        || blob.encoding != "base64"
        || blob.size as u64 > rename_guard::MAX_WORKFLOW_BYTES
    {
        return None;
    }
    let packed: String = blob.content.split_ascii_whitespace().collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(packed)
        .ok()?;
    (bytes.len() == blob.size)
        .then(|| String::from_utf8(bytes).ok())
        .flatten()
}

/// Git's object ID for a file with this content.
pub(super) fn blob_id(content: &[u8]) -> String {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    hash.update(format!("blob {}\0", content.len()).as_bytes());
    hash.update(content);
    hash.finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
