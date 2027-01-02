//! A checkout's disposable map from path stamps to document cache keys. An
//! entry never grants read access: callers must check the original path first.

mod disk;
pub mod source;
pub(crate) mod trigrams;

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use aft_base::native_stat::NativeStat;
use aft_documents::{DocumentError, DocumentText, Format};
use aft_store::{ContentKey, Digest128};
use serde::{Deserialize, Serialize};

pub use disk::DocumentSnapshot;

pub const MAX_DOCUMENTS: usize = 100_000;

/// Document admission is fixed in production. Benchmark binaries may raise
/// the ceiling to measure unchanged discovery and extraction at larger sizes.
pub fn document_limit() -> usize {
    #[cfg(feature = "test-support")]
    {
        static LIMIT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *LIMIT.get_or_init(|| {
            std::env::var("AFT_BENCH_DOCUMENT_LIMIT")
                .ok()
                .and_then(|value| value.parse::<usize>().ok())
                .filter(|value| *value >= MAX_DOCUMENTS)
                .unwrap_or(MAX_DOCUMENTS)
        })
    }
    #[cfg(not(feature = "test-support"))]
    {
        MAX_DOCUMENTS
    }
}

#[derive(Default, Deserialize, Serialize)]
pub struct DocumentList {
    entries: BTreeMap<PathBuf, Entry>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Entry {
    stamp: NativeStat,
    observed_ns: u128,
    identity: DocumentIdentity,
}

impl Entry {
    pub(crate) fn known(&self, current: &NativeStat) -> Option<&DocumentIdentity> {
        if let DocumentIdentity::Document {
            format, version, ..
        } = self.identity
        {
            if version != format.version() {
                return None;
            }
        }
        self.stamp
            .reusable(current, self.observed_ns)
            .then_some(&self.identity)
    }
}

#[derive(Clone, Copy)]
pub struct DocumentFilter<'a> {
    trigrams: Option<trigrams::Filter<'a>>,
    totals: Option<aft_documents::passages::Totals>,
}

impl DocumentFilter<'_> {
    pub(crate) fn may_match(self, required: &[usize]) -> bool {
        self.trigrams.is_none_or(|saved| saved.may_match(required))
    }

    pub(crate) fn passage_totals(self) -> Option<aft_documents::passages::Totals> {
        self.totals
    }
}

impl<'a> From<&'a aft_documents::ScanSummary> for DocumentFilter<'a> {
    fn from(summary: &'a aft_documents::ScanSummary) -> Self {
        Self {
            trigrams: Some(trigrams::Filter::Hex(&summary.trigrams)),
            totals: Some(summary.totals),
        }
    }
}

impl<'a> From<&'a DocumentIdentity> for DocumentFilter<'a> {
    fn from(identity: &'a DocumentIdentity) -> Self {
        let trigrams = match identity {
            DocumentIdentity::Document { trigrams, .. } => {
                trigrams.as_deref().map(trigrams::Filter::Hex)
            }
            DocumentIdentity::NotDocument => None,
        };
        Self {
            trigrams,
            totals: identity.passage_totals(),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub enum DocumentIdentity {
    NotDocument,
    Document {
        format: Format,
        version: u32,
        content: Option<[u8; Digest128::LEN]>,
        failure: Option<DocumentError>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigrams: Option<String>,
        /// Words of the document are missing in its text. A search that the
        /// trigrams answer alone has to say so, too.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        leaves_out_words: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        passage_totals: Option<aft_documents::passages::Totals>,
    },
}

impl DocumentIdentity {
    /// Proof for saved native text, before any separately cached scan is added.
    pub fn from_native_text(content: ContentKey, text: &DocumentText) -> Self {
        Self::from_content(text.format, content, None).with_text(text)
    }

    pub fn from_content(
        format: Format,
        content: ContentKey,
        failure: Option<DocumentError>,
    ) -> Self {
        Self::Document {
            format,
            version: format.version(),
            content: Some(*content.digest().as_bytes()),
            failure,
            trigrams: None,
            leaves_out_words: false,
            passage_totals: None,
        }
    }

    pub fn refuse(format: Format, reason: DocumentError) -> Self {
        Self::Document {
            format,
            version: format.version(),
            content: None,
            failure: Some(reason),
            trigrams: None,
            leaves_out_words: false,
            passage_totals: None,
        }
    }

    pub fn content_key(bytes: [u8; Digest128::LEN]) -> ContentKey {
        ContentKey::from_digest(Digest128::from_bytes(bytes))
    }

    fn with_text(mut self, text: &DocumentText) -> Self {
        if let Self::Document {
            trigrams,
            leaves_out_words,
            passage_totals,
            ..
        } = &mut self
        {
            *trigrams = Some(trigrams::of_document(text));
            *leaves_out_words = text.leaves_out_words();
            *passage_totals = Some(aft_documents::passages::totals(text));
        }
        self
    }

    /// Load scan metadata only for a document that could gain scan text.
    /// A root's stamp can name the same scan as another root's stamp, so use
    /// the current metadata from that shared content entry rather than a copy.
    pub(crate) fn with_scan_metadata(&self, cache: &Path) -> Option<Self> {
        let Self::Document {
            format,
            content: Some(key),
            leaves_out_words: true,
            ..
        } = self
        else {
            return None;
        };
        if !format.supports_scans() {
            return None;
        }
        let summary = aft_documents::DocumentReader::global().scan_summary(
            cache,
            *format,
            Self::content_key(*key),
        )?;
        let mut current = self.clone();
        if let Self::Document {
            trigrams,
            leaves_out_words,
            passage_totals,
            ..
        } = &mut current
        {
            *trigrams = Some(summary.trigrams);
            *leaves_out_words = summary.leaves_out_words;
            *passage_totals = Some(summary.totals);
        }
        Some(current)
    }

    pub(crate) fn might_have_scans(&self, cache: &Path) -> bool {
        let Self::Document {
            format,
            content: Some(content),
            leaves_out_words: true,
            failure: None,
            ..
        } = self
        else {
            return false;
        };
        format.supports_scans()
            && aft_documents::DocumentReader::global()
                .scan_summary(cache, *format, Self::content_key(*content))
                .is_none_or(|summary| summary.pending_pages > 0)
    }

    pub(crate) fn passage_totals(&self) -> Option<aft_documents::passages::Totals> {
        match self {
            Self::Document { passage_totals, .. } => *passage_totals,
            Self::NotDocument => None,
        }
    }

    pub(crate) fn lacks_trigrams(&self) -> bool {
        matches!(
            self,
            Self::Document {
                content: Some(_),
                failure: None,
                trigrams: None,
                ..
            }
        )
    }
}

impl DocumentList {
    /// Remember the file stamp from a read that supplied the picture's bytes.
    /// Future broad searches can use the sidecar without rereading the image.
    pub fn remember_picture(
        cache: &Path,
        root: &Path,
        path: &Path,
        stamp: NativeStat,
        content: ContentKey,
        base: &DocumentText,
    ) {
        let Ok(relative) = path.strip_prefix(root) else {
            return;
        };
        let list = DocumentSnapshot::load(cache, root);
        if list.known(relative, &stamp).is_none() {
            let identity =
                DocumentIdentity::from_content(base.format, content, None).with_text(base);
            let mut changes = Self::default();
            changes.insert(relative.to_path_buf(), stamp, identity);
            let _ = list.publish_updates(cache, root, &changes);
        }
    }

    /// Missing, damaged and older lists all start with no trusted stamps.
    pub fn load(cache: &Path, root: &Path) -> Self {
        disk::load(cache, root).unwrap_or_default()
    }

    pub fn publish(&self, cache: &Path, root: &Path) -> std::io::Result<()> {
        self.publish_reserved(&aft_documents::list_storage::Publication::reserve(
            cache, root,
        ))
    }

    pub(crate) fn publish_reserved(
        &self,
        publication: &aft_documents::list_storage::Publication,
    ) -> std::io::Result<()> {
        publication.publish(|output| disk::encode(self, output))
    }

    pub(crate) fn entry(&self, relative: &Path) -> Option<&Entry> {
        self.entries.get(relative)
    }

    #[cfg(test)]
    pub(crate) fn has_path_for_test(&self, relative: &Path) -> bool {
        self.entry(relative).is_some()
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn known(&self, relative: &Path, current: &NativeStat) -> Option<&DocumentIdentity> {
        self.entry(relative)?.known(current)
    }

    /// Record the path stamp of the opened file, not a fresh stat of the name
    /// after extraction. The caller must discard the entry if the file changed
    /// during the read.
    pub fn insert(&mut self, relative: PathBuf, stamp: NativeStat, identity: DocumentIdentity) {
        // The list on disk holds paths as text. One name that isn't valid text
        // would keep the whole list from being saved; that file is read anew
        // each time instead.
        if relative.to_str().is_some()
            && relative_path(&relative)
            && (self.entries.len() < document_limit() || self.entries.contains_key(&relative))
        {
            self.entries.insert(
                relative,
                Entry {
                    stamp,
                    observed_ns: SystemTime::UNIX_EPOCH
                        .elapsed()
                        .unwrap_or_default()
                        .as_nanos(),
                    identity,
                },
            );
        }
    }

    pub fn remove(&mut self, relative: &Path) -> bool {
        self.entries.remove(relative).is_some()
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&Path) -> bool) -> bool {
        let before = self.entries.len();
        self.entries.retain(|path, _| keep(path));
        self.entries.len() != before
    }
}

pub(crate) fn relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn document_list_is_saved_beside_a_name_that_is_not_valid_text() {
        use std::os::unix::ffi::OsStrExt;
        let cache = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut list = DocumentList::default();
        let names = [&b"caf\xe9.eml"[..], b"plain.eml"].map(std::ffi::OsStr::from_bytes);
        for name in names {
            let path = root.path().join(name);
            std::fs::write(&path, b"Subject: a\n\nb\n").unwrap();
            list.insert(
                name.into(),
                NativeStat::read(&path).unwrap(),
                DocumentIdentity::NotDocument,
            );
        }
        list.publish(cache.path(), root.path()).unwrap();
        let saved = DocumentList::load(cache.path(), root.path());
        assert_eq!(saved.len(), 1);
        assert!(saved.entry(Path::new("plain.eml")).is_some());
    }

    #[test]
    fn document_search_rejects_0870s_unfolded_filter_and_never_writes_its_header() {
        use aft_documents::list_storage;

        // Captured with the 0.87.0 writer after indexing a line
        // containing Kündigung and Straße with its ASCII-only filter.
        const OLD: &[u8] = include_bytes!("../tests/fixtures/document-list-0.87.0.bin");
        const OLD_MAGIC: &[u8] = b"AFT Document List 1\n";
        let frame = OLD.strip_prefix(OLD_MAGIC).unwrap();
        let newline = frame.iter().position(|&byte| byte == b'\n').unwrap();
        let root: PathBuf = serde_json::from_slice(&frame[..newline]).unwrap();
        let payload = &frame[newline + 1 + Digest128::LEN..];
        let list: DocumentList = serde_json::from_slice(payload).unwrap();
        assert!(matches!(
            &list.entries[Path::new("lease.docx")].identity,
            DocumentIdentity::Document {
                trigrams: Some(_),
                passage_totals: None,
                ..
            }
        ));

        let temp = tempfile::tempdir().unwrap();
        // Publish to get the file name used by both versions for this root.
        list.publish(temp.path(), &root).unwrap();
        let path = std::fs::read_dir(temp.path().join("documents/lists"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(&path, OLD).unwrap();
        assert!(list_storage::load(temp.path(), &root).is_none());
        assert!(DocumentList::load(temp.path(), &root).entries.is_empty());

        list.publish(temp.path(), &root).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let frame = bytes.strip_prefix(b"AFT Document List 4\n").unwrap();
        // The 0.87.0 reader checks the old prefix before checking the root or
        // any entry, so the new list is as unusable to it as an absent list.
        assert!(!bytes.starts_with(OLD_MAGIC));
        assert_eq!(DocumentList::load(temp.path(), &root).entries.len(), 1);

        // A list with the previous passage counts must be rebuilt too.
        let prior = [b"AFT Document List 2\n".as_slice(), frame].concat();
        std::fs::write(&path, prior).unwrap();
        assert!(DocumentList::load(temp.path(), &root).entries.is_empty());
    }

    #[test]
    fn document_search_filter_preserves_bm25_totals_and_possible_field_hits() {
        use crate::grep_executor::documents::rank::{Corpus, Query};
        use aft_documents::{Locator, PartKind, TextBuilder};
        use std::time::{Duration, Instant};

        let query = Query::new("kündigung deposits");
        let mut unrelated = TextBuilder::new(1 << 20);
        unrelated.begin(
            PartKind::Page,
            "page 4",
            None,
            1,
            Locator::Page { number: 4 },
        );
        unrelated.line("# Invoice total");
        unrelated.line(&"The date is July. ".repeat(200));
        let unrelated = unrelated.finish(Format::Word, None);
        let content = ContentKey::of(b"unrelated");
        let saved =
            DocumentIdentity::from_content(Format::Word, content, None).with_text(&unrelated);
        let base = Path::new("old invoice.docx");
        let totals = query
            .absent_totals(base, &saved)
            .expect("nonmatch can skip saved text");
        assert!(query
            .absent_totals(Path::new("Eigenkündigung.docx"), &saved)
            .is_none());
        assert!(query
            .absent_totals(
                base,
                &DocumentIdentity::from_content(Format::Word, content, None)
            )
            .is_none());

        let mut metadata_hit = unrelated.clone();
        metadata_hit.parts[0].label = "Deposit accounts".into();
        assert!(query
            .absent_totals(
                base,
                &DocumentIdentity::from_content(Format::Word, content, None)
                    .with_text(&metadata_hit)
            )
            .is_none());

        let mut hit = TextBuilder::new(1024);
        hit.line("An Eigenkündigung does affect the deposit.");
        let hit = hit.finish(Format::Word, None);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut full = query.scan(base, &unrelated, deadline);
        let mut filtered = Corpus::new(&query);
        filtered.add_absent(totals);
        let path = Path::new("notes.docx");
        full.add(query.scan(path, &hit, deadline));
        filtered.add(query.scan(path, &hit, deadline));
        let full = full.ranked();
        let filtered = filtered.ranked();
        assert_eq!(full.len(), 1);
        assert_eq!(filtered.len(), full.len());
        assert_eq!(full[0].score.to_bits(), filtered[0].score.to_bits());
    }

    #[test]
    fn document_list_drops_changed_and_damaged_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let cache = temp.path().join("cache");
        std::fs::create_dir(&root).unwrap();
        let relative = Path::new("notes.docx");
        let file = root.join(relative);
        std::fs::write(&file, b"before").unwrap();
        let stamp = NativeStat::read(&file).unwrap();
        let content = ContentKey::of(b"before");
        let mut list = DocumentList::default();
        list.insert(
            relative.to_owned(),
            stamp.clone(),
            DocumentIdentity::from_content(Format::Word, content, None),
        );
        list.publish(&cache, &root).unwrap();
        let restored = DocumentList::load(&cache, &root);
        assert_eq!(restored.entries.len(), 1);
        if stamp.reuse_supported {
            assert!(
                matches!(restored.known(relative, &stamp), Some(DocumentIdentity::Document { content: Some(key), .. }) if DocumentIdentity::content_key(*key) == content)
            );
        }
        aft_base::file_identity::replace_keeping_times(&file, b"after!");
        let replaced = NativeStat::read(&file).unwrap();
        assert!(restored.known(relative, &replaced).is_none());

        let list_file = std::fs::read_dir(cache.join("documents/lists"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let mut bytes = std::fs::read(&list_file).unwrap();
        let last = bytes.last_mut().unwrap();
        *last ^= 1;
        std::fs::write(&list_file, bytes).unwrap();
        assert!(DocumentList::load(&cache, &root).entries.is_empty());
    }
}
