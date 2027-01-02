use super::{
    conversion, overlay_contents, ContentKey, Extracted, PathKind, PathRecord, StoredRecords,
};
use aft_store::heap::{HeapBytes, Seen};
use aft_store::scan::{ContentKind, ContentSink};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

pub(super) type ScannedSources = HashMap<Vec<u8>, (ContentKey, Vec<u8>)>;

/// Keeps each text file a change scan read, with the digest of those exact
/// bytes. A scan may revisit a scope to find other names of hard-linked files.
#[derive(Default)]
pub(super) struct ChangeSink(Mutex<ScannedSources>);

impl ChangeSink {
    pub(super) fn finish(self) -> ScannedSources {
        self.0.into_inner().expect("no panics while holding it")
    }
}

impl ContentSink for ChangeSink {
    fn read(&self, path: &[u8], key: ContentKey, kind: ContentKind, bytes: &[u8]) {
        if kind != ContentKind::Binary {
            self.0
                .lock()
                .expect("no panics while holding it")
                .insert(path.to_vec(), (key, bytes.to_vec()));
        }
    }
}

/// A recording prepares just enough to extract a changed path on demand.
pub(super) struct ChangeContent {
    source: Mutex<Option<Arc<RecordedSource>>>,
    extracted: OnceLock<Extracted>,
}

pub(super) struct RecordedSource {
    /// The relative path and language identify how to extract this content.
    pub(super) path: Vec<u8>,
    pub(super) language: String,
    pub(super) content: ContentKey,
    len: usize,
    kept: Option<Arc<Vec<u8>>>,
}

#[derive(Debug)]
pub(super) enum InputError {
    /// The checkout no longer proves the digest used by this change.
    Rerecord,
    Decode(String),
}

impl RecordedSource {
    pub(super) fn new(record: &PathRecord, bytes: Vec<u8>, keep: bool) -> Self {
        Self {
            path: record.path.to_vec(),
            language: record.language.to_string(),
            content: record.content,
            len: bytes.len(),
            kept: keep.then(|| overlay_contents::source(record.content, bytes)),
        }
    }

    pub(super) fn bytes(&self, root: &Path) -> Option<Cow<'_, [u8]>> {
        if let Some(kept) = &self.kept {
            return Some(Cow::Borrowed(kept));
        }
        let relative = crate::data_layer::vectors::native_path(&self.path)?;
        let _own = crate::project_content::work_for_project(root);
        let mut reader =
            crate::project_content::reader_bounded_local(&root.join(relative), None).ok()?;
        if reader.size_at_open() != self.len as u64 {
            return None;
        }
        // Read one byte past the expected end, so an append that races the
        // read cannot prove an unchanged file just by matching its prefix.
        let bytes = reader.append(Vec::new(), self.len.checked_add(1)?).ok()?;
        (bytes.len() == self.len && ContentKey::of(&bytes) == self.content)
            .then_some(Cow::Owned(bytes))
    }
}

impl ChangeContent {
    pub(super) fn nothing() -> Arc<Self> {
        Arc::new(Self {
            source: Mutex::new(None),
            extracted: OnceLock::from(Extracted::Nothing),
        })
    }

    pub(super) fn recorded(record: &PathRecord, bytes: Vec<u8>, keep: bool) -> Arc<Self> {
        if !matches!(record.kind, PathKind::Text | PathKind::Large) || record.language.is_empty() {
            return Self::nothing();
        }
        Arc::new(Self {
            source: Mutex::new(Some(Arc::new(RecordedSource::new(record, bytes, keep)))),
            extracted: OnceLock::new(),
        })
    }

    /// Hands the first decoded input directly to the refresh. A later
    /// refresh decodes the record rather than rereading the file.
    pub(super) fn input(
        &self,
        root: &Path,
        stored: &StoredRecords,
    ) -> Result<conversion::ChangeInput, InputError> {
        let decode = |extracted: &Extracted| extracted.decode_input().map_err(InputError::Decode);
        if let Some(extracted) = self.peek() {
            return decode(extracted);
        }
        let Some(source) = self.source() else {
            return decode(self.get());
        };
        let Some(bytes) = source.bytes(root) else {
            // A concurrent extraction may have proved this digest already.
            return self.peek().map_or(Err(InputError::Rerecord), decode);
        };
        let mut input = None;
        let extracted = self.extracted.get_or_init(|| {
            let (extracted, decoded) = conversion::extract_recorded(&source, &bytes, stored);
            input = Some(decoded);
            extracted
        });
        if input.is_some() {
            // Publish the record before clearing the source so a query for
            // TODO markers always finds either the source or its parse.
            self.release_source();
        }
        input.map_or_else(|| decode(extracted), Ok)
    }

    fn release_source(&self) {
        *self
            .source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    #[cfg(test)]
    pub(super) fn set_extracted_for_test(&self, extracted: Extracted) {
        assert!(self.extracted.set(extracted).is_ok());
        self.release_source();
    }

    pub(super) fn source(&self) -> Option<Arc<RecordedSource>> {
        self.source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(super) fn get(&self) -> &Extracted {
        self.peek().expect("the refresh extracted this change")
    }

    pub(super) fn peek(&self) -> Option<&Extracted> {
        self.extracted.get()
    }
}

aft_store::heap_bytes_of_fields!(ChangeContent { source, extracted });

impl HeapBytes for RecordedSource {
    fn heap_bytes(&self, seen: &mut Seen) -> usize {
        self.path.heap_bytes(seen)
            + self.language.heap_bytes(seen)
            + if seen.leaves_out_process_shared() {
                0
            } else {
                self.kept.heap_bytes(seen)
            }
    }
}
