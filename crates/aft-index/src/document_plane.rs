//! Rebuildable document vectors. This family lives beside `data/`, never
//! inside a code family whose catalogue an older AFT can reclaim.

mod disk;
mod upkeep;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aft_store::family::Snapshot;
use aft_store::ids::{Digest128, FamilyId};
use aft_store::vector::{Member, ModelIdentity, SearchRequest, SharedVectorIndex, TextDigest};
use serde::{Deserialize, Serialize};

pub const DIRECTORY: &str = "document-vectors-v1";
pub const PASSAGES_PER_FOLDER: usize = 300_000;

/// A denied or disconnected ancestor does not prove that its descendants are gone.
pub(crate) fn gone_below(path: &Path, boundary: &Path) -> bool {
    for ancestor in path.ancestors() {
        if !ancestor.starts_with(boundary) {
            break;
        }
        match std::fs::symlink_metadata(ancestor) {
            Ok(metadata) => return ancestor != path && metadata.is_dir(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    false
}

const MODEL: &str = "aft_document_passages";

pub(crate) fn family_id() -> FamilyId {
    FamilyId::from_digest(Digest128::of(DIRECTORY.as_bytes()))
}

#[derive(Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct PassageKey([u8; Digest128::LEN]);

impl PassageKey {
    pub fn of(text: &str) -> Self {
        Self(*TextDigest::of(text.as_bytes()).digest().as_bytes())
    }

    fn text(self) -> TextDigest {
        TextDigest::from_digest(Digest128::from_bytes(self.0))
    }
}

/// File name and headings are fields of the embedding text, but a directory
/// or a current line number is not part of its identity.
pub fn passage_input(path: &Path, passage: &aft_documents::passages::Passage<'_>) -> String {
    let mut text = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    for label in passage.labels() {
        text.push('\n');
        text.push_str(label);
    }
    text.push('\n');
    text.push_str(passage.text);
    text
}

pub fn is_note(path: &Path) -> bool {
    path.extension()
        .and_then(|ending| ending.to_str())
        .is_some_and(|ending| {
            matches!(
                ending.to_ascii_lowercase().as_str(),
                "md" | "markdown" | "txt" | "rst" | "org" | "html" | "htm"
            )
        })
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct PreparedFile {
    /// Ordered digest of all current passage inputs, not the document's raw
    /// file hash. New source lines (including extracted text) can invalidate it.
    digest: [u8; Digest128::LEN],
    passages: Vec<PassageKey>,
}

impl PreparedFile {
    pub(crate) fn new(all: &[PassageKey], indexed: Vec<PassageKey>) -> Self {
        let mut hash = blake3::Hasher::new();
        for key in all {
            hash.update(&key.0);
        }
        Self {
            digest: *Digest128::from_hash(&hash.finalize()).as_bytes(),
            passages: indexed,
        }
    }

    pub(crate) fn digest(&self) -> Digest128 {
        Digest128::from_bytes(self.digest)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Membership {
    root: PathBuf,
    model: String,
    used_ms: u64,
    files: BTreeMap<PathBuf, PreparedFile>,
}

impl Membership {
    pub(crate) fn new(root: PathBuf, model: String) -> Self {
        Self {
            root,
            model,
            used_ms: 0,
            files: BTreeMap::new(),
        }
    }

    pub(crate) fn files(&self) -> impl Iterator<Item = &Path> {
        self.files.keys().map(PathBuf::as_path)
    }

    pub(crate) fn prepared(&self, path: &Path, file: &PreparedFile) -> bool {
        self.files
            .get(path)
            .is_some_and(|old| old.digest == file.digest && old.passages == file.passages)
    }

    pub(crate) fn cached_rows(
        &self,
        path: &Path,
        digest: Digest128,
        count: usize,
    ) -> Option<&[PassageKey]> {
        let file = self.files.get(path)?;
        (file.digest() == digest && file.passages.len() == count).then_some(&file.passages)
    }

    pub(crate) fn passages(&self) -> usize {
        self.files.values().map(|file| file.passages.len()).sum()
    }

    pub(crate) fn ready_files(&self) -> usize {
        self.files
            .values()
            .filter(|file| !file.passages.is_empty())
            .count()
    }

    pub(crate) fn visit_due(&self) -> bool {
        !self.files.is_empty() && disk::clock_ms().saturating_sub(self.used_ms) >= 5 * 60 * 1000
    }
}

pub struct DocumentVectors {
    // Keep the generation alive so a writer can compact or retire packs while
    // a question is using this index.
    _snapshot: Snapshot,
    index: SharedVectorIndex,
    membership: Membership,
}

impl DocumentVectors {
    pub fn model_key(&self) -> &str {
        &self.membership.model
    }

    pub fn bytes(&self) -> u64 {
        self._snapshot
            .manifest()
            .segments()
            .iter()
            .map(|segment| segment.len)
            .sum()
    }

    pub(crate) fn missing<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a PassageKey>,
    ) -> Vec<PassageKey> {
        let index = self.index.index();
        keys.into_iter()
            .copied()
            .filter(|key| index.locate(key.text()).is_none())
            .collect()
    }

    pub(crate) fn has_rows(&self, keys: &[PassageKey]) -> bool {
        let index = self.index.index();
        keys.iter().all(|key| index.locate(key.text()).is_some())
    }

    fn existing_vector(&self, key: PassageKey) -> Option<Vec<f32>> {
        let index = self.index.index();
        index.vector(index.locate(key.text())?).ok()
    }

    /// Scope was checked against the current file listing. The caller must
    /// still obtain current text and verify the winning passage keys before display.
    pub fn closest(
        &self,
        query: &[f32],
        k: usize,
        mut admits: impl FnMut(&Path) -> bool,
    ) -> Option<Vec<MeaningHit<'_>>> {
        let index = self.index.index();
        let mut candidates = Vec::new();
        let mut refs = Vec::new();
        for (file, membership) in &self.membership.files {
            if !admits(file) {
                continue;
            }
            for key in membership.passages.iter().copied() {
                if let Some(unit) = index.locate(key.text()) {
                    candidates.push(Member {
                        unit,
                        exported: false,
                    });
                    refs.push((file.as_path(), key));
                }
            }
        }
        let members = index.member_set(&candidates).ok()?;
        let results = index
            .search(
                &members,
                &SearchRequest {
                    query,
                    k,
                    rescore_limit: None,
                },
            )
            .ok()?;
        Some(
            results
                .hits
                .into_iter()
                .map(|hit| {
                    let (file, key) = refs[hit.member as usize];
                    MeaningHit {
                        file,
                        key,
                        score: hit.score,
                    }
                })
                .collect(),
        )
    }
}

pub struct MeaningHit<'a> {
    /// Relative to the vector plane's checkout root.
    pub file: &'a Path,
    pub key: PassageKey,
    pub score: f32,
}

/// A metadata-only check for the containing folder. A plain checkout can
/// contain nested repositories, which never give their files to this plane.
pub fn plain_parent(path: &Path, checked: &mut HashMap<PathBuf, bool>) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    *checked
        .entry(parent.to_path_buf())
        .or_insert_with(|| crate::grep_executor::documents::is_plain(parent))
}

const MIN_PICTURE_BYTES: u64 = 30 * 1024;

/// A metadata-only eligibility check shared by idle OCR and broad search.
pub(crate) fn picture_can_fill(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let excluded = relative
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .any(|component| {
            let name = component.as_os_str().to_string_lossy().to_ascii_lowercase();
            [".photoslibrary", ".lrdata", ".aplibrary", ".app"]
                .iter()
                .any(|ending| name.ends_with(ending))
                || matches!(
                    name.as_str(),
                    "applications"
                        | "application support"
                        | "appdata"
                        | "program files"
                        | "program files (x86)"
                        | "windowsapps"
                        | "cache"
                        | "caches"
                        | ".cache"
                )
        });
    !excluded
        && std::fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.is_file()
                && (MIN_PICTURE_BYTES..=aft_documents::PICTURE_FILE_BYTES).contains(&meta.len())
                && aft_base::cloud_files::require_local_metadata(path, &meta).is_ok()
        })
}

#[cfg(test)]
#[test]
fn pictures_idle_skips_small_files_and_excluded_trees_below_the_indexed_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("AppData/Local/Temp/project");
    for (name, bytes, expected) in [
        ("mail.jpg", MIN_PICTURE_BYTES, true),
        ("tiny.jpg", MIN_PICTURE_BYTES - 1, false),
        ("Family.PhotosLibrary/mail.jpg", MIN_PICTURE_BYTES, false),
        ("Catalog.lrdata/mail.jpg", MIN_PICTURE_BYTES, false),
        ("Mail.aplibrary/mail.jpg", MIN_PICTURE_BYTES, false),
        ("Suite.app/Contents/mail.jpg", MIN_PICTURE_BYTES, false),
        ("AppData/Local/mail.jpg", MIN_PICTURE_BYTES, false),
        (".cache/mail.jpg", MIN_PICTURE_BYTES, false),
        #[cfg(target_os = "macos")]
        ("mail.heif", MIN_PICTURE_BYTES, true),
        #[cfg(target_os = "macos")]
        ("tiny.heic", MIN_PICTURE_BYTES - 1, false),
        #[cfg(target_os = "macos")]
        ("Family.PhotosLibrary/mail.heic", MIN_PICTURE_BYTES, false),
    ] {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0; bytes as usize]).unwrap();
        assert_eq!(picture_can_fill(&root, &path), expected, "{name}");
    }
}

fn identity(model: &str, dimensions: usize) -> Option<ModelIdentity> {
    Some(ModelIdentity {
        name: MODEL.into(),
        revision: model.into(),
        dimensions: u32::try_from(dimensions).ok()?,
        normalized: false,
        text_template: 1,
        chunk_template: 1,
    })
}

pub(crate) use disk::{Store, StoreError};

type NewVectors = HashMap<PassageKey, Vec<f32>>;
type Segment = aft_store::segment::Segment;
type SharedSegment = Arc<Segment>;
