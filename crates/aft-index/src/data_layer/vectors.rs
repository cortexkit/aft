//! Meaning search on the data layer: each file content cut into today's
//! chunks, the chunks' vectors stored once per family, and exact searches
//! over a checkout's view.
//!
//! A file's chunks are today's semantic chunks
//! ([`crate::semantic_index::chunk_view_file`]): one per symbol, plus a
//! summary chunk for files with few top-level exports, each with the text
//! today's index embeds. A chunk's vector is keyed by the model and the
//! digest of that text, and a file's chunk map by its content and path (the
//! text names the path), so every checkout and every commit holding the
//! same file at the same path shares them, and a fill embeds only text no
//! checkout embedded before. Each map also keeps what a search shows for
//! its chunks (name, kind, lines, snippet), so results come from the store
//! alone, never from files on disk that may have changed since.
//!
//! Vectors are published in segments of their own, in generations that
//! change no checkout's state. Coverage is worked out when a view is
//! searched, from its members and the chunk maps the newest generation
//! holds. The plane keeps its own snapshot of that generation and pairs it
//! with the view's members; everything here is keyed by content, so any
//! such pairing answers as one generation would.
//!
//! A search returns today's `SemanticIndex::search_filtered` answer over
//! the same vectors: the same chunks, in the same order, with the same
//! score bits. Its members are the view's files in path order and each
//! file's chunks in chunk order, which is the order equal scores keep.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aft_store::cache::BlockCache;
use aft_store::checkout::{CheckoutState, PathKind, PathRecord};
use aft_store::family::{Family, Publication, Snapshot, WriteSession};
use aft_store::ids::{ContentKey, Digest128, Generation, SegmentId};
use aft_store::names::PathName;
use aft_store::segment::{KnownSection, Segment};
use aft_store::shared_list::SharedList;
use aft_store::vector::{
    Chunk, ChunkDetail, ChunkMapKey, FileDetails, Member, ModelId, ModelIdentity, SearchRequest,
    SharedVectorIndex, TextDigest, VectorIndex, VectorSectionsBuilder, VectorSegment,
};

use super::checkout::{Checkout, CheckoutView, DataError, DiskWrite, WriteClass};
use super::old_index::OldIndex;
use crate::semantic_index::{
    chunk_view_file, execute_build_embedding_batch, is_semantic_indexed_extension,
    BuildEmbeddingRow, EmbedTextCaps, SemanticIndexFingerprint, SemanticResult,
};
use crate::symbols::SymbolKind;

mod compaction_log;
mod left_out;
mod member_files;
mod merge_memory;
mod stored;

use super::document_notes;
use aft_base::read_deny::{self, ReadDeny};
use left_out::LeftOut;
pub(super) use member_files::memory as member_lists_memory;
use member_files::{position_of, FileMembers, Prepared, PreparedSlot, SearchFile, FILES};
pub(super) use stored::memory as stored_vectors_memory;
use stored::StoredVectors;

use compaction_log::{Check as MergeCheck, Outcome as MergeOutcome, Phase as MergePhase};

/// What the vector plane reads and publishes through, lent by
/// [`Checkout::vector_parts`].
pub(crate) struct VectorParts<'c> {
    pub(crate) family: &'c Family,
    pub(crate) cache: &'c Arc<BlockCache>,
    pub(crate) root: &'c Path,
    /// Every section a segment of the family can hold: vector segments sit
    /// in the same generations as text and call-graph ones.
    pub(crate) known: Vec<KnownSection>,
}

/// Version of the template that builds the text sent to the embedder:
/// today's symbol and file-summary texts. The caps that shorten them are in
/// the model's revision.
const TEXT_TEMPLATE: u32 = 1;

/// Model identity strings are stored up to this length; a longer one is
/// replaced by its digest.
const MAX_IDENTITY_STRING: usize = 4096;

/// How a plane cuts files into chunks and which model embeds them.
#[derive(Clone, Debug)]
pub struct Producer {
    model: ModelIdentity,
    caps: EmbedTextCaps,
    fastembed: bool,
    synapse_default_pin: Option<Arc<crate::synapse_embed::SynapseIdentity>>,
}

impl Producer {
    /// The producer of today's semantic index configured as `fingerprint`.
    /// The model's revision is the whole fingerprint (backend, address, text
    /// caps, chunking version and any Synapse identity), so two
    /// configurations share vectors exactly when today's index would reuse
    /// them.
    #[must_use]
    pub fn from_fingerprint(fingerprint: &SemanticIndexFingerprint) -> Self {
        let bounded = |text: String| {
            if text.len() <= MAX_IDENTITY_STRING {
                text
            } else {
                format!("blake3:{}", blake3::hash(text.as_bytes()).to_hex())
            }
        };
        Self {
            model: ModelIdentity {
                name: bounded(fingerprint.model.clone()),
                revision: bounded(fingerprint.as_string()),
                dimensions: u32::try_from(fingerprint.dimension).unwrap_or(u32::MAX),
                // Today's fingerprint does not record it; scores are cosine
                // either way.
                normalized: false,
                text_template: TEXT_TEMPLATE,
                chunk_template: fingerprint.chunking_version,
            },
            caps: fingerprint.embed_text_caps,
            fastembed: fingerprint.backend == "fastembed",
            synapse_default_pin: fingerprint.synapse_default_pin().map(Arc::new),
        }
    }

    #[must_use]
    pub fn model(&self) -> &ModelIdentity {
        &self.model
    }

    /// A producer of vectors stored under `model`, cutting with today's
    /// default caps: for measurements that search and merge a family's
    /// stored vectors and embed nothing.
    #[doc(hidden)]
    #[must_use]
    pub fn for_stored_model(model: ModelIdentity) -> Self {
        Self {
            model,
            caps: EmbedTextCaps::default(),
            fastembed: false,
            synapse_default_pin: None,
        }
    }
}

/// `path` (relative to the root, `/`-separated) in the platform's own form,
/// as today's index names files and builds their embedded text. `None` for
/// a path this platform cannot name.
pub(super) fn native_path(path: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(path)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(path)
            .ok()
            .map(|path| PathBuf::from(path.replace('/', std::path::MAIN_SEPARATOR_STR)))
    }
}

/// Whether meaning search covers the file at `path`: today's semantic
/// index embeds files with its name or extension.
#[cfg(test)]
fn is_semantic_path(path: &[u8]) -> bool {
    semantic_language(path).is_some()
}

/// Whether the file can be embedded and, if so, which downloaded grammar
/// it needs. Classification only needs a borrowed path, even on Windows
/// where `Path` also recognizes `/` as a separator.
fn semantic_language(path: &[u8]) -> Option<Option<&'static str>> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt as _;
        Path::new(std::ffi::OsStr::from_bytes(path))
    };
    #[cfg(not(unix))]
    let path = Path::new(std::str::from_utf8(path).ok()?);
    let downloaded = super::grammar::downloaded_language(path);
    // SystemVerilog is outlined and zoomed but not embedded for meaning search.
    (downloaded.is_some_and(|language| language != "systemverilog")
        || is_semantic_indexed_extension(path))
    .then_some(downloaded)
}

fn downloaded_language(path: &[u8]) -> Option<&'static str> {
    super::grammar::downloaded_language(&native_path(path)?)
}

/// Only downloaded-grammar chunk maps carry grammar identity. Vector text digests and every
/// built-in map keep their existing inputs, so unchanged text stays reusable.
fn map_content(content: ContentKey, path: &[u8]) -> ContentKey {
    let Some(language) = downloaded_language(path) else {
        return content;
    };
    // Keep the original derivation domain: changing it invalidates stored Luau maps.
    let mut hash = blake3::Hasher::new_derive_key("aft Luau grammar chunk map");
    hash.update(content.digest().as_bytes());
    hash.update(super::content::keyed_language(language).as_bytes());
    ContentKey::from_digest(aft_store::ids::Digest128::from_hash(&hash.finalize()))
}

fn outline_failed_reason(language: &str) -> String {
    let name = crate::grammar_state::display_name(language);
    format!("Meaning search skipped this {name} file because AFT could not extract its outline.")
}

fn cut_stored(
    view: &CheckoutView,
    path: &[u8],
    language: &str,
    bytes: &[u8],
    caps: EmbedTextCaps,
) -> Result<Cut, DataError> {
    let Some(relative) = native_path(path) else {
        return Ok(Cut::Failed(outline_failed_reason(language)));
    };
    if view
        .current_state()
        .get(path)
        .is_none_or(|record| record.language != language)
    {
        return Ok(Cut::Failed(outline_failed_reason(language)));
    }
    let Some(outline) = view.outline_symbols(path)? else {
        return Ok(Cut::Failed(outline_failed_reason(language)));
    };
    let symbols = outline
        .symbols
        .iter()
        .filter_map(super::content::symbol_from_outline)
        .collect::<Vec<_>>();
    let source = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => return Ok(Cut::Failed(error.to_string())),
    };
    let chunks = crate::semantic_index::symbols_to_chunks_with_caps(
        &view.root().join(relative),
        &symbols,
        source,
        view.root(),
        caps,
    );
    Ok(Cut::Chunks(
        chunks
            .into_iter()
            .map(|chunk| CutChunk {
                exported: chunk.exported,
                detail: ChunkDetail {
                    kind: kind_code(&chunk.kind),
                    start_line: chunk.start_line,
                    end_line: chunk.end_line,
                    name: chunk.name,
                    qualified_name: chunk.qualified_name,
                    snippet: chunk.snippet,
                    failure: None,
                },
                text: chunk.embed_text,
            })
            .collect(),
    ))
}

/// The code a chunk's kind is stored as.
fn kind_code(kind: &SymbolKind) -> u8 {
    match kind {
        SymbolKind::Function | SymbolKind::Task => 0,
        SymbolKind::Kernel => 1,
        SymbolKind::Class | SymbolKind::Module | SymbolKind::Package => 2,
        SymbolKind::Method => 3,
        SymbolKind::Struct => 4,
        SymbolKind::Interface => 5,
        SymbolKind::Enum => 6,
        SymbolKind::TypeAlias => 7,
        SymbolKind::Variable => 8,
        SymbolKind::Heading => 9,
        SymbolKind::FileSummary => 10,
        SymbolKind::Macro => {
            unreachable!("navigation-only macro cannot be stored as a search chunk")
        }
    }
}

/// The kind stored as `code`.
pub(super) fn kind_of(code: u8) -> Option<SymbolKind> {
    Some(match code {
        0 => SymbolKind::Function,
        1 => SymbolKind::Kernel,
        2 => SymbolKind::Class,
        3 => SymbolKind::Method,
        4 => SymbolKind::Struct,
        5 => SymbolKind::Interface,
        6 => SymbolKind::Enum,
        7 => SymbolKind::TypeAlias,
        8 => SymbolKind::Variable,
        9 => SymbolKind::Heading,
        10 => SymbolKind::FileSummary,
        _ => return None,
    })
}

/// One chunk of a file as a fill embeds it and a search shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct CutChunk {
    /// The exact text sent to the embedder.
    pub text: String,
    pub exported: bool,
    pub detail: ChunkDetail,
}

/// What cutting one file's bytes into chunks gave.
#[derive(Clone, Debug, PartialEq)]
pub enum Cut {
    /// The file's chunks, in today's order; none for a file over today's
    /// size limit or with nothing to embed.
    Chunks(Vec<CutChunk>),
    /// The bytes cannot be chunked (not UTF-8, or a parse failure), as
    /// today's index reports them.
    Failed(String),
}

/// Cuts the content `bytes` of the file at `path` (relative to `root`) into
/// today's chunks under `caps`.
pub fn cut_file(root: &Path, path: &[u8], bytes: &[u8], caps: EmbedTextCaps) -> Cut {
    let Some(relative) = native_path(path) else {
        return Cut::Failed("the path cannot be named on this platform".to_string());
    };
    // A minified bundle's chunks say nothing a search could use: it is a
    // file with nothing to embed, as one the chunker does not read is.
    if std::str::from_utf8(path).is_ok_and(|path| crate::file_kind::is_minified(path, bytes)) {
        return Cut::Chunks(Vec::new());
    }
    match chunk_view_file(root, &relative, bytes, caps) {
        Ok(chunks) => Cut::Chunks(
            chunks
                .unwrap_or_default()
                .into_iter()
                .map(|chunk| CutChunk {
                    exported: chunk.exported,
                    detail: ChunkDetail {
                        kind: kind_code(&chunk.kind),
                        start_line: chunk.start_line,
                        end_line: chunk.end_line,
                        name: chunk.name,
                        qualified_name: chunk.qualified_name,
                        snippet: chunk.snippet,
                        failure: None,
                    },
                    text: chunk.embed_text,
                })
                .collect(),
        ),
        Err(reason) => Cut::Failed(reason),
    }
}

fn store_error(error: impl std::fmt::Display + 'static) -> DataError {
    DataError::store(error)
}

/// How much of a checkout meaning search covers, worked out from its
/// members and the chunk maps the store holds. Every member file meaning
/// search applies to is in exactly one of the file counts.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Coverage {
    /// Files excluded by parsing availability or configuration, not fill failures.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skipped_parses: Vec<(PathBuf, String)>,
    /// Member files considered for meaning search, including named exclusions.
    pub files: usize,
    /// Files whose every chunk has a vector or a recorded failure,
    /// files with no chunks included.
    pub files_embedded: usize,
    /// Files over today's 4 MiB limit: no chunks, as today.
    pub files_too_large: usize,
    /// Files that could not be read or cut into chunks, with why.
    pub files_failed: Vec<(PathBuf, String)>,
    /// Members with no local source and no previously indexed content.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cloud_only: Vec<PathBuf>,
    /// Files within `semantic.max_files` still waiting for vectors.
    pub pending: Vec<PathBuf>,
    /// Files past `semantic.max_files` that no checkout has embedded.
    pub past_cap: usize,
    /// Chunks of the files cut so far; the pending files' are not known
    /// yet.
    pub chunks: usize,
    /// Of those, chunks with a vector.
    pub chunks_embedded: usize,
    /// Chunks the embedder refused: their file, name and why.
    pub chunks_failed: Vec<(PathBuf, String, String)>,
}

impl Coverage {
    /// Whether every source is accounted for without excluded downloaded-grammar outlines
    /// or unfilled work. Other files that cannot be read or cut into chunks
    /// remain terminal outcomes: they are counted and never queued again for
    /// the same content, preserving the built-in languages' coverage policy.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.pending.is_empty()
            && self.past_cap == 0
            && self.skipped_parses.is_empty()
            && self.cloud_only.is_empty()
            && self.grammar_outline_failures().next().is_none()
    }

    #[doc(hidden)]
    pub fn grammar_outline_failures(&self) -> impl Iterator<Item = &(PathBuf, String)> {
        self.files_failed.iter().filter(|(path, reason)| {
            super::grammar::downloaded_language(path)
                .is_some_and(|language| *reason == outline_failed_reason(language))
        })
    }
}

/// One member file of a checkout state that meaning search applies to, as
/// the store holds it.
struct Surveyed {
    gap: Option<String>,
    path: PathName,
    kind: PathKind,
    content: ContentKey,
    /// Within the first `semantic.max_files` such files, in path order.
    admitted: bool,
    /// Its chunk map, and the position of the segment holding it in the
    /// plane's index; `None` when no segment has one.
    map: Option<(u32, Vec<Chunk>)>,
    /// Its position in the earlier survey's files, when that survey found
    /// the same content with every chunk embedded. `map` is not read then.
    kept: Option<usize>,
}

fn semantic_paths(
    state: &CheckoutState,
) -> impl Iterator<Item = (&PathRecord, Option<&'static str>)> {
    state.paths().iter().filter_map(|record| {
        if record.kind == PathKind::Symlink {
            return None;
        }
        let downloaded = semantic_language(&record.path)?;
        (!(record.kind == PathKind::Binary && downloaded.is_some())).then_some((record, downloaded))
    })
}

pub(super) fn has_semantic_paths(view: &CheckoutView) -> bool {
    semantic_paths(view.current_state()).next().is_some()
}

fn meaning_gap<'a>(
    state: &'a CheckoutState,
    callgraph: bool,
    record: &PathRecord,
    downloaded: Option<&str>,
) -> Option<Cow<'a, str>> {
    if let Some(language) = downloaded.filter(|_| !callgraph) {
        return Some(Cow::Owned(super::grammar::meaning_callgraph_off_reason(
            language,
        )));
    }
    // Built-in languages are chunked straight from the file text, so they
    // embed even when the call-graph parse was skipped. A language served by
    // a downloaded grammar is chunked from the symbol outline its parse
    // stored, so a file whose parse was skipped has nothing to embed.
    state
        .skipped_parses()
        .get(record.path.as_slice())
        .map(String::as_str)
        .filter(|reason| downloaded.is_some() || *reason != super::grammar::INVALID_UTF8_REASON)
        .map(Cow::Borrowed)
}

/// The member files of `state` meaning search applies to, in path order,
/// each with its chunk map under `loaded`.
fn survey(
    view: &CheckoutView,
    loaded: &Loaded,
    index: Option<&VectorIndex<'_>>,
    max_files: usize,
    earlier: Option<&Members>,
    left_out: &mut LeftOut,
) -> Result<Vec<Surveyed>, DataError> {
    let state = view.current_state();
    let mut files = Vec::new();
    // Both lists are in path order, so one pass over each pairs them.
    let mut earlier = earlier
        .map(|members| &members.files)
        .into_iter()
        .flatten()
        .enumerate()
        .peekable();
    let mut applicable = 0;
    for (record, downloaded) in semantic_paths(state) {
        if left_out.holds(&record.path) {
            continue;
        }
        let gap = meaning_gap(state, view.planes().callgraph, record, downloaded);
        let can_fill = gap.is_none() && record.kind != PathKind::CloudOnly;
        let admitted = can_fill && applicable < max_files;
        if can_fill {
            applicable += 1;
        }
        while earlier
            .next_if(|(_, file)| file.path < record.path)
            .is_some()
        {}
        let kept = earlier
            .peek()
            .filter(|(_, file)| {
                file.embedded()
                    && gap.is_none()
                    && record.kind.has_content()
                    && record.path == file.path
                    && file.content == record.content
            })
            .map(|(position, _)| *position);
        let map = match index.filter(|_| gap.is_none() && kept.is_none()) {
            Some(index) if record.kind.has_content() => {
                loaded.chunk_map(index, record.content, &record.path)?
            }
            _ => None,
        };
        files.push(Surveyed {
            gap: gap.map(Cow::into_owned),
            path: record.path.clone(),
            kind: record.kind,
            content: record.content,
            admitted,
            map,
            kept,
        });
    }
    Ok(files)
}

/// The newest generation of the family the plane has read vectors from.
struct Loaded {
    generation: Generation,
    /// The generation `vectors` were read from. Later ones with the same
    /// vector segments keep them, and with them the members prepared for
    /// them.
    vectors_from: Generation,
    /// Keeps the generation's files on disk while the plane reads them.
    _snapshot: Option<Snapshot>,
    /// The model's vectors in the generation's segments, shared with every
    /// plane that reads the same segments.
    vectors: Arc<StoredVectors>,
    /// The generation's segments that hold no vectors of this model, so
    /// the next generation opens none of them again.
    other: HashSet<SegmentId>,
}

impl std::ops::Deref for Loaded {
    type Target = StoredVectors;

    fn deref(&self) -> &StoredVectors {
        &self.vectors
    }
}

impl Loaded {
    fn empty() -> Self {
        Self {
            generation: Generation::EMPTY,
            vectors_from: Generation::EMPTY,
            _snapshot: None,
            vectors: Arc::default(),
            other: HashSet::new(),
        }
    }

    /// The newest generation of the family, read with what `previous`
    /// already read: segments are immutable and their ids never reused, so
    /// a segment `previous` opened is the same file in any generation.
    fn read(
        parts: &VectorParts<'_>,
        model: &ModelIdentity,
        previous: &Self,
    ) -> Result<Self, DataError> {
        let snapshot = parts.family.snapshot().map_err(store_error)?;
        let mut segments = Vec::new();
        let mut other = HashSet::new();
        for entry in snapshot.manifest().segments() {
            if previous.other.contains(&entry.id) {
                other.insert(entry.id);
                continue;
            }
            let segment = match previous.open.get(&entry.id) {
                Some(segment) => Arc::clone(segment),
                None => {
                    let segment = snapshot
                        .open_shared_segment(entry.id, &parts.known, parts.cache)
                        .map_err(store_error)?;
                    // Only the section list: opening the vectors reads and
                    // checks every scan row, which building the index does.
                    if !segment
                        .sections()
                        .any(|(_, section)| is_vector_section(&section))
                    {
                        other.insert(entry.id);
                        continue;
                    }
                    segment
                }
            };
            segments.push(segment);
        }
        if previous._snapshot.is_some()
            && segments.len() == previous.open.len()
            && segments
                .iter()
                .all(|segment| previous.open.contains_key(&segment.id()))
        {
            // Segments never change, so the same ones hold the same vectors
            // and chunk maps at the same positions.
            return Ok(Self {
                generation: snapshot.generation(),
                vectors_from: previous.vectors_from,
                _snapshot: Some(snapshot),
                vectors: Arc::clone(&previous.vectors),
                other,
            });
        }
        let vectors = StoredVectors::of(parts.family.dir(), model, &segments, &previous.vectors)?;
        other.extend(
            segments
                .iter()
                .map(|segment| segment.id())
                .filter(|id| !vectors.open.contains_key(id)),
        );
        Ok(Self {
            generation: snapshot.generation(),
            vectors_from: snapshot.generation(),
            _snapshot: Some(snapshot),
            vectors,
            other,
        })
    }

    /// The newest chunk map of the file at `path` with `content`, and the
    /// position of the segment holding it.
    fn chunk_map(
        &self,
        index: &VectorIndex<'_>,
        content: ContentKey,
        path: &[u8],
    ) -> Result<Option<(u32, Vec<Chunk>)>, DataError> {
        let content = map_content(content, path);
        let Some(&holder) = self.maps.get(&ChunkMapKey::new(content, path)) else {
            return Ok(None);
        };
        #[cfg(test)]
        SURVEY_MAP_LOADS.with(|loads| loads.set(loads.get() + 1));
        let chunks = index.segments()[holder as usize]
            .chunk_map(content, path)
            .map_err(store_error)?
            .ok_or_else(|| DataError::Store("a listed chunk map is missing".to_string()))?;
        Ok(Some((holder, chunks)))
    }

    /// The details stored with the chunk map held by segment `holder`.
    fn details(
        index: &VectorIndex<'_>,
        holder: u32,
        content: ContentKey,
        path: &[u8],
    ) -> Result<FileDetails, DataError> {
        let content = map_content(content, path);
        index.segments()[holder as usize]
            .chunk_details(content, path)
            .map_err(store_error)?
            .ok_or_else(|| DataError::Store("a chunk map has no details".to_string()))
    }
}

/// A view's members under one loaded generation.
struct Members {
    /// Searches prepare their members without changing the text view.
    memory_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// The view's text generation, and the generation the vectors were read
    /// from ([`Loaded::vectors_from`]): the cache key.
    view: String,
    parse_gaps: aft_store::ids::Digest128,
    vectors_from: Generation,
    left_out: LeftOut,
    /// Every file with a member, in path order, each with its members in
    /// chunk order.
    files: SharedList<SearchFile>,
    /// How many members the files have; `None` when the generation holds no
    /// vectors of the model.
    count: Option<usize>,
    coverage: Coverage,
    past_cap_outside_closed_data: usize,
    /// Where the members its last search kept are prepared for searching.
    prepared: PreparedSlot,
}

impl Members {
    fn matches(
        &self,
        view: &str,
        parse_gaps: Digest128,
        vectors_from: Generation,
        denied: Option<&ReadDeny>,
        hold_notes: bool,
    ) -> bool {
        self.view == view
            && self.parse_gaps == parse_gaps
            && self.vectors_from == vectors_from
            && self.left_out.is_for(denied)
            && self.left_out.holds_notes() == hold_notes
    }

    /// The members of the files `included` names, by file, prepared for
    /// `index`; kept for the next search that names the same files.
    fn prepared(
        &self,
        index: &VectorIndex<'_>,
        included: Vec<bool>,
    ) -> Result<Arc<Prepared>, DataError> {
        let (prepared, now) = self
            .prepared
            .members(&self.files, included, |files| {
                let mut members = Vec::with_capacity(self.count.unwrap_or(0));
                files.for_each(|file| file.members.add_to(index, &mut members));
                index.member_set(&members)
            })
            .map_err(store_error)?;
        if now {
            self.memory_epoch
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
        Ok(prepared)
    }

    fn empty(view: &CheckoutView, vectors_from: Generation) -> Self {
        Self {
            memory_epoch: view.memory_epoch_counter(),
            view: view.text_generation(),
            parse_gaps: view.parse_gaps_identity(),
            vectors_from,
            left_out: LeftOut::default(),
            files: SharedList::default(),
            count: None,
            prepared: PreparedSlot::new(),
            coverage: Coverage::default(),
            past_cap_outside_closed_data: 0,
        }
    }

    /// `view`'s members under `loaded`. An edit changes few of a view's files,
    /// and reading every other file's chunk map again costs milliseconds per
    /// edit, so files `earlier` found fully embedded with the same content are
    /// copied from it. An `earlier` survey of other vectors is not used: its
    /// members name vectors by their position in that index.
    fn build(
        view: &CheckoutView,
        loaded: &Loaded,
        max_files: usize,
        earlier: Option<&Self>,
        denied: Option<&ReadDeny>,
        hold_notes: bool,
    ) -> Result<Self, DataError> {
        let earlier = earlier.filter(|earlier| earlier.vectors_from == loaded.vectors_from);
        #[cfg(any(test, feature = "test-support"))]
        STATUS_MEMBER_BUILDS.with(|count| count.set(count.get() + 1));
        let index = loaded.shared.as_deref().map(SharedVectorIndex::index);
        let mut left_out = LeftOut::new(denied, view.root()).holding_notes(hold_notes);
        let surveyed = survey(
            view,
            loaded,
            index.as_ref(),
            max_files,
            earlier,
            &mut left_out,
        )?;
        let absolute = |path: &[u8]| {
            view.root()
                .join(native_path(path).expect("surveyed paths have a native form"))
        };
        let overlaps_data =
            crate::project_content::root_may_contain_closed_cortexkit_data(view.root());
        let mut members = Self::empty(view, loaded.vectors_from);
        let mut files = SharedList::builder(&FILES);
        let mut count = 0;
        members.left_out = left_out;
        members.coverage.files = surveyed.len();
        // The same snapshot serves requests with CortexKit data open or closed.
        // Count both gaps without keeping another list of paths in memory.
        let record_unembedded = |members: &mut Self, file: &Surveyed| {
            if file.admitted {
                members.coverage.pending.push(absolute(&file.path));
            } else {
                members.coverage.past_cap += 1;
                if !overlaps_data
                    || !crate::project_content::is_cortexkit_data_outside_carveouts(&absolute(
                        &file.path,
                    ))
                {
                    members.past_cap_outside_closed_data += 1;
                }
            }
        };
        for file in &surveyed {
            let coverage = &mut members.coverage;
            if file.kind == PathKind::CloudOnly {
                coverage.cloud_only.push(absolute(&file.path));
                continue;
            }
            if let Some(reason) = &file.gap {
                coverage
                    .skipped_parses
                    .push((absolute(&file.path), reason.clone()));
                continue;
            }
            match file.kind {
                PathKind::Oversize => {
                    coverage.files_too_large += 1;
                    continue;
                }
                PathKind::Unreadable => {
                    coverage.files_failed.push((
                        absolute(&file.path),
                        "the file could not be read".to_string(),
                    ));
                    continue;
                }
                _ => {}
            }
            if let (Some(earlier), Some(kept)) = (earlier, file.kept) {
                let kept = &earlier.files[kept];
                coverage.chunks += kept.members.len();
                coverage.chunks_embedded += kept.members.len();
                coverage.files_embedded += 1;
                count += kept.members.len();
                files.push(kept.clone());
                continue;
            }
            let (Some(index), Some((holder, chunks))) = (index.as_ref(), &file.map) else {
                record_unembedded(&mut members, file);
                continue;
            };
            let details = || Loaded::details(index, *holder, file.content, &file.path);
            if chunks.is_empty() {
                if let Some(reason) = details()?.failure {
                    coverage.files_failed.push((absolute(&file.path), reason));
                } else {
                    coverage.files_embedded += 1;
                }
                continue;
            }
            let mut found = Vec::new();
            let mut positions = Vec::new();
            let mut missing = false;
            let mut refused = false;
            for (position, chunk) in chunks.iter().enumerate() {
                coverage.chunks += 1;
                if let Some(unit) = index.locate(chunk.text) {
                    coverage.chunks_embedded += 1;
                    found.push(Member {
                        unit,
                        exported: chunk.exported,
                    });
                    positions.push(u32::try_from(position).map_err(store_error)?);
                } else if chunk.failed {
                    refused = true;
                } else {
                    missing = true;
                }
            }
            if refused {
                let path = absolute(&file.path);
                for (chunk, detail) in chunks.iter().zip(details()?.chunks) {
                    if chunk.failed && index.locate(chunk.text).is_none() {
                        coverage.chunks_failed.push((
                            path.clone(),
                            detail.name,
                            detail.failure.unwrap_or_default(),
                        ));
                    }
                }
            }
            if !missing {
                coverage.files_embedded += 1;
            } else {
                record_unembedded(&mut members, file);
            }
            if !found.is_empty() {
                count += found.len();
                files.push(SearchFile {
                    path: file.path.clone(),
                    content: file.content,
                    holder: index.segments()[*holder as usize].id(),
                    members: FileMembers::new(index, &found),
                    chunks: (missing || refused).then(|| positions.into_boxed_slice()),
                });
            }
        }
        members.files = files.finish();
        members.count = index.is_some().then_some(count);
        Ok(members)
    }
}

/// One view's meaning search over one generation of the family's vectors:
/// what [`VectorPlane::snapshot`] pinned. Every search and coverage read
/// through it answers from that same generation, however many fills land
/// meanwhile.
#[derive(Clone)]
pub struct MeaningSnapshot {
    loaded: Arc<Loaded>,
    members: Arc<Members>,
    root: PathBuf,
    dimensions: usize,
    fastembed: bool,
    synapse_default_pin: Option<Arc<crate::synapse_embed::SynapseIdentity>>,
}

impl std::fmt::Debug for MeaningSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MeaningSnapshot")
            .field("generation", &self.loaded.generation)
            .field("view", &self.members.view)
            .field("coverage", &self.members.coverage)
            .finish_non_exhaustive()
    }
}

impl MeaningSnapshot {
    /// Whether a search under `denied` leaves out files of the path numbered
    /// `entry`. A plane that only reads another repository's vectors doesn't
    /// follow the setting, so there the files themselves tell.
    #[doc(hidden)]
    pub fn left_out(&self, denied: &ReadDeny, entry: usize) -> bool {
        if self.members.left_out.is_for(Some(denied)) {
            return self.members.left_out.met(entry);
        }
        let below = denied.below(&self.root);
        self.members
            .files
            .iter()
            .any(|file| below.entry_of_member(&file.path) == Some(entry))
    }

    pub(super) fn past_cap_outside_closed_data(&self) -> usize {
        self.members.past_cap_outside_closed_data
    }

    /// With no semantic paths, there are no vectors to read and no model to identify.
    pub(super) fn empty(view: &CheckoutView) -> Self {
        Self {
            loaded: Arc::new(Loaded::empty()),
            members: Arc::new(Members::empty(view, Generation::EMPTY)),
            root: view.root().to_path_buf(),
            dimensions: 0,
            fastembed: false,
            synapse_default_pin: None,
        }
    }

    pub(super) fn synapse_default_pin(&self) -> Option<&crate::synapse_embed::SynapseIdentity> {
        self.synapse_default_pin.as_deref()
    }

    pub(super) fn uses_fastembed(&self) -> bool {
        self.fastembed
    }

    /// How much of the view this generation covers.
    #[must_use]
    pub fn coverage(&self) -> &Coverage {
        &self.members.coverage
    }

    /// The generation of the family's vectors the snapshot reads.
    #[must_use]
    pub fn generation(&self) -> Generation {
        self.loaded.generation
    }

    /// The view's text generation the members were read under.
    #[must_use]
    pub fn view_generation(&self) -> &str {
        &self.members.view
    }

    /// The checkout's root folder, which result paths are joined to.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The model's vector length: a query of another length finds nothing.
    #[must_use]
    pub fn dimensions(&self) -> usize {
        self.dimensions
    }

    /// Chunks with a vector that a search can return.
    #[must_use]
    pub fn chunks(&self) -> usize {
        self.members.count.unwrap_or(0)
    }

    /// Score only this file's members without disturbing the filtered-search cache.
    #[doc(hidden)]
    pub fn best_file_score(&self, query: &[f32], path: &Path) -> Result<Option<f32>, DataError> {
        let members = &self.members;
        let (Some(shared), Some(_), Ok(relative)) = (
            &self.loaded.shared,
            members.count,
            path.strip_prefix(&self.root),
        ) else {
            return Ok(None);
        };
        if query.len() != self.dimensions || query.iter().any(|value| !value.is_finite()) {
            return Ok(None);
        }
        let Ok(key) = aft_store::scan::path_bytes(relative) else {
            return Ok(None);
        };
        let Some(file) = members.files.find(&key) else {
            return Ok(None);
        };
        let index = shared.index();
        let mut of_file = Vec::with_capacity(file.members.len());
        file.members.add_to(&index, &mut of_file);
        let set = index.member_set(&of_file).map_err(store_error)?;
        let found = index
            .search(
                &set,
                &SearchRequest {
                    query,
                    k: 1,
                    rescore_limit: None,
                },
            )
            .map_err(store_error)?;
        let Some(hit) = found.hits.first() else {
            return Ok(None);
        };
        let details = Loaded::details(
            &index,
            position_of(&index, file.holder),
            file.content,
            &file.path,
        )?;
        let detail = &details.chunks[file.chunk_of(hit.member as usize)];
        if kind_of(detail.kind).is_none() {
            return Err(DataError::Store(
                "a chunk's kind code is unknown".to_string(),
            ));
        }
        Ok(Some(hit.score))
    }

    /// The `top_k` chunks closest to `query`, among files whose absolute
    /// path `include` accepts: today's `search_filtered` answer over the
    /// same vectors, as its rows. As today, a query of another dimension or
    /// with a component that is not finite finds nothing.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn search(
        &self,
        query: &[f32],
        top_k: usize,
        include: &dyn Fn(&Path) -> bool,
    ) -> Result<Vec<SemanticResult>, DataError> {
        let mut results = Vec::new();
        let members = &self.members;
        let (Some(shared), Some(_)) = (&self.loaded.shared, members.count) else {
            return Ok(results);
        };
        if top_k == 0
            || shared.vectors() == 0
            || query.len() != self.dimensions
            || query.iter().any(|value| !value.is_finite())
        {
            return Ok(results);
        }
        let index = shared.index();
        let root = &self.root;
        let absolute = |path: &[u8]| root.join(native_path(path).expect("members have one"));
        let included: Vec<bool> = members
            .files
            .iter()
            .map(|file| include(&absolute(&file.path)))
            .collect();
        // Where each searched file's members start among the searched ones.
        let mut starts = Vec::with_capacity(included.len());
        let mut start = 0;
        for (position, file) in members.files.iter().enumerate() {
            if included[position] {
                starts.push((start, position));
                start += file.members.len();
            }
        }
        // Today filters before choosing the top k, so excluded files never
        // take a place. Preparing the kept files' members keeps their order,
        // and so their ties.
        let set = &members.prepared(&index, included)?.set;
        let found = index
            .search(
                set,
                &SearchRequest {
                    query,
                    k: top_k,
                    rescore_limit: None,
                },
            )
            .map_err(store_error)?;
        let mut details: HashMap<usize, FileDetails> = HashMap::new();
        for hit in found.hits {
            let member = hit.member as usize;
            let searched = starts.partition_point(|(start, _)| *start <= member) - 1;
            let (start, file_index) = starts[searched];
            let file = &members.files[file_index];
            if let std::collections::hash_map::Entry::Vacant(slot) = details.entry(file_index) {
                slot.insert(Loaded::details(
                    &index,
                    position_of(&index, file.holder),
                    file.content,
                    &file.path,
                )?);
            }
            let detail = &details[&file_index].chunks[file.chunk_of(member - start)];
            let kind = kind_of(detail.kind)
                .ok_or_else(|| DataError::Store("a chunk's kind code is unknown".to_string()))?;
            results.push(SemanticResult {
                file: absolute(&file.path),
                name: detail.name.clone(),
                qualified_name: detail.qualified_name.clone(),
                kind,
                start_line: detail.start_line,
                end_line: detail.end_line,
                exported: set.member(member).exported,
                snippet: detail.snippet.clone(),
                score: hit.score,
                rank_score: hit.score,
                cap_protected: false,
                source: "semantic",
            });
        }
        Ok(results)
    }
}

/// What a meaning search found, and how much of the checkout it covered.
#[derive(Debug)]
pub struct MeaningAnswer {
    /// Today's result rows, best first.
    pub results: Vec<SemanticResult>,
    pub coverage: Coverage,
}

/// How much one fill may do at a time.
#[derive(Clone, Copy, Debug)]
pub struct FillBudget {
    /// Texts per embedder call.
    pub max_batch: usize,
    /// Files whose vectors are published together, so a long fill keeps
    /// its progress in steps and searches see it as it goes.
    pub files_per_round: usize,
}

impl Default for FillBudget {
    fn default() -> Self {
        Self {
            max_batch: 64,
            files_per_round: 256,
        }
    }
}

/// Vector bytes one round collects at most before it publishes, well under
/// the 256 MiB a segment may hold.
const ROUND_BYTES: usize = 64 << 20;

/// How long a fill waits for another process to release the store's
/// writer, as a build does.
const WRITER_WAIT: Duration = Duration::from_secs(60);

/// How long a fill round waits for another fill of the same repository
/// before it stops and is tried again later. Another round holds the lock
/// while it embeds up to a round of files, which a slow local model can
/// take minutes over.
const FILL_WAIT: Duration = Duration::from_secs(600);

/// The file in a family's folder whose lock a fill round holds while it
/// embeds and publishes (see [`FillLock`]). The store ignores names it does
/// not write.
pub(super) const FILL_LOCK: &str = "vector-fill.lock";

/// One fill round's hold on its repository: while one round, in any
/// process, embeds texts and publishes them, every other round of the
/// repository waits, and then reads what it published before choosing what
/// to embed. So two checkouts of one repository, in one process or two,
/// never send the same text to the embedder. Released when dropped.
struct FillLock {
    _file: std::fs::File,
}

impl FillLock {
    /// Takes the lock of the family in `dir` if no other fill holds it.
    fn try_take(dir: &Path) -> Result<Option<Self>, DataError> {
        let path = dir.join(FILL_LOCK);
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .map_err(|error| fill_lock_error(&path, error))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(fill_lock_error(&path, error)),
        }
    }

    /// Takes the lock of the family in `dir`, waiting up to [`FILL_WAIT`];
    /// `waiting` hears once if it has to wait.
    fn take(dir: &Path, waiting: &mut dyn FnMut()) -> Result<Self, DataError> {
        let path = dir.join(FILL_LOCK);
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options
            .open(&path)
            .map_err(|error| fill_lock_error(&path, error))?;
        let deadline = Instant::now() + FILL_WAIT;
        let mut told = false;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(fill_lock_error(&path, error));
                }
            }
            if !told {
                waiting();
                told = true;
            }
            if crate::executor::current_job_cancelled() {
                return Err(DataError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(DataError::Busy(format!(
                    "another fill of this repository held {} for over {} s",
                    path.display(),
                    FILL_WAIT.as_secs()
                )));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Blocks until no other fill holds the fill lock of the family in `dir`,
/// without polling, then lets it go at once: for a fill that stopped because
/// another fill held the lock, so it can start again once that one is done.
///
/// # Errors
///
/// When the lock file cannot be opened or locked.
pub(super) fn wait_for_other_fill(dir: &Path) -> Result<(), DataError> {
    let path = dir.join(FILL_LOCK);
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options
        .open(&path)
        .map_err(|error| fill_lock_error(&path, error))?;
    file.lock().map_err(|error| fill_lock_error(&path, error))
}

fn fill_lock_error(path: &Path, error: std::io::Error) -> DataError {
    if crate::disk_full::is_disk_full(&error) {
        DataError::DiskFull
    } else {
        DataError::Store(format!("{}: {error}", path.display()))
    }
}

/// How far a fill has come, reported after each round it publishes, and
/// when a round starts and stops waiting for another process's fill.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct FillProgress {
    /// Files this fill has finished, of the files it set out to fill.
    pub files_done: usize,
    pub files_total: usize,
    /// Texts embedded so far.
    pub chunks_embedded: usize,
    /// Vectors taken from the old meaning index so far (see
    /// [`super::old_index`]).
    pub chunks_imported: usize,
    /// The round is waiting for another fill of the same repository, in
    /// this process or another, to publish what it is embedding.
    pub waiting: bool,
    /// When the round this report ends stored what it filled (vectors and
    /// chunk maps, published as one segment), in milliseconds since the
    /// Unix epoch; `None` when the round stored nothing, and on the reports
    /// a wait sends.
    pub stored_at_ms: Option<u64>,
}

/// Milliseconds since the Unix epoch now.
pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// What one fill did.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct FillReport {
    /// Member files meaning search applies to, and how many of them are
    /// within `semantic.max_files`.
    pub files: usize,
    pub files_admitted: usize,
    /// Admitted files whose chunks some checkout had already embedded.
    pub files_already_embedded: usize,
    /// Files this fill set out to fill.
    pub files_queued: usize,
    /// Files whose chunk maps this fill published.
    pub files_filled: usize,
    /// Of those, files that could not be cut into chunks (recorded).
    pub files_failed: usize,
    /// Files whose bytes on disk no longer match the checkout's state, left
    /// for the fill after the change is recorded.
    pub files_changed: usize,
    /// Luau files waiting for the refresh's forced publication. That
    /// publication starts the next fill; they do not spin a fill job chain.
    #[serde(skip_serializing_if = "no_files")]
    pub files_awaiting_publication: usize,
    /// Files not finished when the fill stopped early.
    pub files_left: usize,
    /// Chunks of the files this fill cut, how many of their texts already
    /// had vectors, how many it took from the old meaning index, how many
    /// it embedded, and how many the embedder refused.
    pub chunks: usize,
    pub chunks_reused: usize,
    pub chunks_imported: usize,
    pub chunks_embedded: usize,
    pub chunks_refused: usize,
    pub embed_calls: usize,
    pub segments_published: usize,
    pub segment_bytes: u64,
    pub read_ms: f64,
    pub chunk_ms: f64,
    /// Time spent reading the old meaning index and matching its rows.
    pub import_ms: f64,
    pub embed_ms: f64,
    pub publish_ms: f64,
    /// Files another fill of the repository published while this one
    /// waited for it, which this one then left alone.
    pub files_filled_elsewhere: usize,
    /// Time spent waiting for other fills of the repository.
    pub wait_ms: f64,
    /// Merges of the family's vector segments this fill ran after its
    /// rounds (see [`VectorPlane::merge_segments`]), the segments they
    /// merged, and their time.
    pub merges: usize,
    pub merged_segments: usize,
    pub merge_ms: f64,
    /// Why the fill stopped before finishing; what it published stands.
    pub error: Option<String>,
    /// A round that may not wait found another fill of the repository
    /// holding its lock, and stopped before reading any file.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub blocked_by_other_fill: bool,
    #[serde(skip)]
    pub(super) waiting_for_power: bool,
}

fn no_files(value: &usize) -> bool {
    *value == 0
}

/// Vector segments of the plane's model a family keeps before a fill round
/// tries to merge them, not counting those too large to merge with each
/// other. Each round publishes one, folds never copy vectors, and without
/// merging a vector segment leaves only once no checkout reaches any of its
/// vectors. After three days, vectors occupied 133 of one family's 212
/// segments and 291 of another's 335.
const MERGE_AT: usize = 8;

/// A larger segment joins a merge only when the smaller segments selected
/// so far total at least a quarter of its file size. This keeps small edits
/// from repeatedly rewriting the same large segment.
const MERGE_SIZE_RATIO: u64 = 4;

/// A vector segment written less than this long ago is left out of a
/// merge. Its vectors may be reached only by a checkout's changes that are
/// not published yet, which no merge can see; a checkout publishes its
/// changes within minutes of going quiet.
const MERGE_GRACE: Duration = Duration::from_secs(600);

/// What a merge of vector segments did.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct MergeReport {
    /// Segments holding the model's vectors in the generation it read.
    pub examined: usize,
    /// Segments merged into the new one, and their length together.
    pub merged: usize,
    pub merged_bytes: u64,
    /// Chunk maps and vectors the new segment holds, and its length.
    pub chunk_maps: usize,
    pub vectors: usize,
    pub segment_bytes: u64,
    /// Chunk maps and vectors the merged segments held that are not what a
    /// reader reaches there (none reaches them, or a newer segment holds
    /// them too), left out.
    pub dropped_chunk_maps: usize,
    pub dropped_vectors: usize,
    /// Files the reclamation after publishing removed, or why it could not
    /// run (the publication stands either way).
    pub reclaimed_files: usize,
    pub reclaim_error: Option<String>,
    pub ms: f64,
}

/// One checkout's meaning search: its fill and its searches.
pub struct VectorPlane {
    checkout: Arc<Checkout>,
    producer: Producer,
    max_files: usize,
    /// The paths whose files are neither embedded nor searched.
    read_deny: Arc<read_deny::Live>,
    hold_notes: Arc<std::sync::atomic::AtomicBool>,
    loaded: Mutex<Arc<Loaded>>,
    members: Mutex<Option<Arc<Members>>>,
    coverage_rebuild: AtomicU8,
    fill_queue: Mutex<Option<FillQueue>>,
    /// The old meaning index whose vectors fills take where they match.
    old: Option<OldIndex>,
    /// When a fill round merges the family's vector segments.
    merge: MergeLimits,
    merge_due: Mutex<Option<(Generation, u64)>>,
}

const REBUILD_IDLE: u8 = 0;
const REBUILD_RUNNING: u8 = 1;
const REBUILD_DIRTY: u8 = 2;

/// Owns the plane's single queued or running status rebuild. Dropping the
/// job without running it (for example, on executor refusal) makes it idle.
pub(super) struct CoverageRebuild {
    plane: Arc<VectorPlane>,
    active: bool,
}

impl CoverageRebuild {
    pub(super) fn run(mut self, cancelled: impl Fn(&Arc<VectorPlane>) -> bool) -> bool {
        let mut surveyed = false;
        loop {
            // Pick up requests made while queued by reading the latest view.
            // Requests arriving after this point get one more cache check.
            self.plane
                .coverage_rebuild
                .store(REBUILD_RUNNING, Ordering::Release);
            if cancelled(&self.plane) {
                return false;
            }
            if let Some(view) = self.plane.checkout.view() {
                surveyed |= self.plane.snapshot(&view).is_ok();
            }
            if self
                .plane
                .coverage_rebuild
                .compare_exchange(
                    REBUILD_RUNNING,
                    REBUILD_IDLE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                self.active = false;
                return surveyed && !cancelled(&self.plane);
            }
        }
    }
}

impl Drop for CoverageRebuild {
    fn drop(&mut self) {
        if self.active {
            self.plane
                .coverage_rebuild
                .store(REBUILD_IDLE, Ordering::Release);
        }
    }
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

pub(super) struct FillPriority<'a> {
    pub(super) changed: &'a std::collections::BTreeSet<Vec<u8>>,
    pub(super) battery_paused: bool,
}

pub(super) fn path_was_changed(changed: &std::collections::BTreeSet<Vec<u8>>, path: &[u8]) -> bool {
    changed.contains(path)
        || path
            .iter()
            .enumerate()
            .any(|(at, byte)| *byte == b'/' && changed.contains(&path[..at]))
}

impl VectorPlane {
    /// The plane of `checkout` for `producer`, filling at most `max_files`
    /// files (`semantic.max_files`).
    #[must_use]
    pub fn new(checkout: Arc<Checkout>, producer: Producer, max_files: usize) -> Self {
        Self {
            checkout,
            producer,
            max_files,
            read_deny: Arc::default(),
            hold_notes: Arc::default(),
            loaded: Mutex::new(Arc::new(Loaded::empty())),
            members: Mutex::new(None),
            coverage_rebuild: AtomicU8::new(REBUILD_IDLE),
            fill_queue: Mutex::new(None),
            old: None,
            merge: MergeLimits::default(),
            merge_due: Mutex::default(),
        }
    }

    /// Makes this plane leave out the files under `read_deny`'s paths.
    #[must_use]
    pub(crate) fn leaving_out(mut self, read_deny: Arc<read_deny::Live>) -> Self {
        self.read_deny = read_deny;
        self
    }

    pub(crate) fn holding_notes(mut self, hold_notes: Arc<std::sync::atomic::AtomicBool>) -> Self {
        self.hold_notes = hold_notes;
        self
    }

    fn notes_held(&self) -> bool {
        self.hold_notes.load(Ordering::Acquire)
    }

    /// Makes this plane's merges take vector segments written at least
    /// `grace` ago, instead of [`MERGE_GRACE`]. For tests and measurement.
    #[doc(hidden)]
    #[must_use]
    pub fn with_merge_grace(mut self, grace: Duration) -> Self {
        self.merge.grace = grace;
        self
    }

    /// Makes this plane's fills take a chunk's vector from `old`, the old
    /// meaning index, where it holds one for exactly that chunk (see
    /// [`super::old_index`]), instead of embedding it. An index made for
    /// another model than the plane's is not used.
    #[must_use]
    pub fn reusing_old_index(mut self, old: OldIndex) -> Self {
        if Producer::from_fingerprint(old.configured()).model == self.producer.model {
            self.old = Some(old);
        } else {
            crate::slog_warn!(
                "data layer meaning fill: the old meaning index was offered for another model than {}",
                self.producer.model.name
            );
        }
        self
    }

    /// The old meaning index's vectors for `chunks` of the file at `path`
    /// with content `bytes`, one slot per chunk; empty without an old
    /// index.
    fn old_vectors(&self, path: &[u8], bytes: &[u8], chunks: &[CutChunk]) -> Vec<Option<Vec<f32>>> {
        self.old
            .as_ref()
            .and_then(OldIndex::snapshot)
            .map_or_else(Vec::new, |snapshot| snapshot.vectors(path, bytes, chunks))
    }

    /// The vector the family's newest generation holds for `text` under
    /// this plane's model, if any: for measurements that compare the
    /// vectors of two stores.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn stored_vector(&self, text: &str) -> Result<Option<Vec<f32>>, DataError> {
        let loaded = self.load()?;
        let Some(index) = loaded.shared.as_deref().map(SharedVectorIndex::index) else {
            return Ok(None);
        };
        let Some(unit) = index.locate(TextDigest::of(text.as_bytes())) else {
            return Ok(None);
        };
        index.vector(unit).map(Some).map_err(store_error)
    }

    /// The family's newest generation, read again only when a newer one
    /// has been published. Finding that nothing newer was published costs
    /// one listing of the family's directory: no store file is opened, no
    /// lock taken and no lease written. Only a manifest numbered above the
    /// loaded generation is opened and checked, and only a valid newer one
    /// is read through a snapshot.
    fn load(&self) -> Result<Arc<Loaded>, DataError> {
        let parts = self.checkout.vector_parts();
        let held = Arc::clone(&self.loaded.lock().expect("no panics while holding it"));
        if !parts
            .family
            .has_manifest_above(held.generation)
            .map_err(store_error)?
        {
            return Ok(held);
        }
        let newest = parts.family.newest_generation().map_err(store_error)?;
        if held.generation >= newest {
            return Ok(held);
        }
        let read = Arc::new(Loaded::read(&parts, &self.producer.model, &held)?);
        let mut loaded = self.loaded.lock().expect("no panics while holding it");
        if loaded.generation >= read.generation {
            return Ok(Arc::clone(&loaded));
        }
        let retired = std::mem::replace(&mut *loaded, Arc::clone(&read));
        self.checkout.touch_memory();
        drop(loaded);
        drop(retired);
        Ok(read)
    }

    /// The members of the pinned `view` and `loaded` pair. Only the current
    /// pair can populate the shared cache.
    fn members(&self, view: &CheckoutView, loaded: &Loaded) -> Result<Arc<Members>, DataError> {
        let denied = self.read_deny.now();
        self.members_with(view, loaded, denied.as_ref(), |earlier, hold_notes| {
            Members::build(
                view,
                loaded,
                self.max_files,
                earlier,
                denied.as_ref(),
                hold_notes,
            )
        })
    }

    fn members_with(
        &self,
        view: &CheckoutView,
        loaded: &Loaded,
        denied: Option<&ReadDeny>,
        build: impl FnOnce(Option<&Members>, bool) -> Result<Members, DataError>,
    ) -> Result<Arc<Members>, DataError> {
        let key = view.text_generation();
        let parse_gaps = view.parse_gaps_identity();
        let hold_notes = self.notes_held();
        let matches = |members: &Arc<Members>| {
            members.matches(&key, parse_gaps, loaded.vectors_from, denied, hold_notes)
        };
        let cached = self.members.lock().expect("no panics while holding it");
        if let Some(members) = cached.as_ref().filter(|members| matches(members)) {
            return Ok(Arc::clone(members));
        }
        let earlier = cached.as_ref().map(Arc::clone);
        drop(cached);
        let members = Arc::new(build(earlier.as_deref(), hold_notes)?);
        let Some((selected, retired)) = self.checkout.with_current_meaning_view(view, || {
            // Keep both identities stable through installation. Searches
            // that pinned older inputs still get their own coherent survey.
            let current = self.loaded.lock().expect("no panics while holding it");
            if current.vectors_from != loaded.vectors_from || self.notes_held() != hold_notes {
                return (Arc::clone(&members), None);
            }
            let mut cached = self.members.lock().expect("no panics while holding it");
            if let Some(existing) = cached.as_ref().filter(|existing| matches(existing)) {
                return (Arc::clone(existing), None);
            }
            let retired = cached.replace(Arc::clone(&members));
            self.checkout.touch_memory();
            (Arc::clone(&members), retired)
        }) else {
            return Ok(members);
        };
        drop(retired);
        Ok(selected)
    }

    /// How much of `view` meaning search covers now.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn coverage(&self, view: &CheckoutView) -> Result<Coverage, DataError> {
        let loaded = self.load()?;
        Ok(self.members(view, &loaded)?.coverage.clone())
    }

    /// `view`'s meaning search over the generation of the family's vectors
    /// this plane read last, without looking for a newer one: looking costs
    /// a listing of the family's directory per call. A fill reads the newest
    /// generation as it starts and after each round it publishes;
    /// [`Self::refresh`] reads it on demand.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn snapshot(&self, view: &CheckoutView) -> Result<MeaningSnapshot, DataError> {
        let loaded = Arc::clone(&self.loaded.lock().expect("no panics while holding it"));
        let members = self.members(view, &loaded)?;
        Ok(MeaningSnapshot {
            loaded,
            members,
            root: view.root().to_path_buf(),
            dimensions: self.producer.model.dimensions as usize,
            fastembed: self.producer.fastembed,
            synapse_default_pin: self.producer.synapse_default_pin.clone(),
        })
    }

    /// A snapshot only if this exact text view and vector generation were
    /// already surveyed. Status must not rebuild members on its own thread.
    #[doc(hidden)]
    pub fn cached_snapshot(&self, view: &CheckoutView) -> Option<MeaningSnapshot> {
        let key = view.text_generation();
        let parse_gaps = view.parse_gaps_identity();
        let denied = self.read_deny.now();
        let (loaded, members) = {
            let loaded = self.loaded.try_lock().ok()?;
            let cached = self.members.try_lock().ok()?;
            let members = cached.as_ref().filter(|members| {
                members.matches(
                    &key,
                    parse_gaps,
                    loaded.vectors_from,
                    denied.as_ref(),
                    self.notes_held(),
                )
            })?;
            (Arc::clone(&loaded), Arc::clone(members))
        };
        Some(MeaningSnapshot {
            loaded,
            members,
            root: view.root().to_path_buf(),
            dimensions: self.producer.model.dimensions as usize,
            fastembed: self.producer.fastembed,
            synapse_default_pin: self.producer.synapse_default_pin.clone(),
        })
    }

    pub(super) fn request_coverage_rebuild(self: &Arc<Self>) -> Option<CoverageRebuild> {
        let previous = self.coverage_rebuild.swap(REBUILD_DIRTY, Ordering::AcqRel);
        (previous == REBUILD_IDLE).then(|| CoverageRebuild {
            plane: Arc::clone(self),
            active: true,
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn with_members_lock_for_test(&self, run: impl FnOnce()) {
        let _members = self.members.lock().unwrap();
        run();
    }

    #[cfg(feature = "test-hooks")]
    fn hold_members_for_status_test(&self) {
        let Some(gate) = std::env::var_os("AFT_TEST_VECTOR_MEMBERS_GATE").map(PathBuf::from) else {
            return;
        };
        if !gate.exists() {
            return;
        }
        let _owner = self.members.lock().expect("no panics while holding it");
        std::fs::write(gate.with_extension("waiting"), b"").expect("signal vector members gate");
        let deadline = Instant::now() + Duration::from_secs(30);
        while gate.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Reads the family's newest generation, if it is newer than the one
    /// the plane read last. When nothing newer was published this lists the
    /// family's directory and does nothing else (see [`Self::load`]).
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn refresh(&self) -> Result<(), DataError> {
        self.load().map(drop)
    }

    /// How many generations older than `newest` the one the plane keeps on
    /// disk is; 0 when it has read none.
    pub(super) fn generations_behind(&self, newest: Generation) -> u64 {
        let loaded = self.loaded.lock().expect("no panics while holding it");
        match loaded._snapshot {
            Some(_) => newest.get().saturating_sub(loaded.generation.get()),
            None => 0,
        }
    }

    /// The producer whose vectors this plane reads and fills.
    #[must_use]
    pub fn producer(&self) -> &Producer {
        &self.producer
    }

    /// The `top_k` chunks of `view` closest to `query`, among files whose
    /// absolute path `include` accepts: today's `search_filtered` answer
    /// over the same vectors, as its rows, with the checkout's coverage.
    /// As today, a query of another dimension or with a component that is
    /// not finite finds nothing.
    ///
    /// # Errors
    ///
    /// When the store cannot be read.
    pub fn search(
        &self,
        view: &CheckoutView,
        query: &[f32],
        top_k: usize,
        include: &dyn Fn(&Path) -> bool,
    ) -> Result<MeaningAnswer, DataError> {
        self.refresh()?;
        let snapshot = self.snapshot(view)?;
        Ok(MeaningAnswer {
            results: snapshot.search(query, top_k, include)?,
            coverage: snapshot.coverage().clone(),
        })
    }
}

/// One file a fill round cut: each chunk with the digest of its text, or
/// why the file could not be cut.
struct RoundFile {
    path: Vec<u8>,
    content: ContentKey,
    chunks: Result<Vec<(TextDigest, CutChunk)>, String>,
}

/// Pending work across background jobs, each of which normally publishes
/// one batch. Keeping just path and content keys does not keep an older
/// checkout view or vector snapshot alive.
struct FillQueue {
    text: String,
    parse_gaps: Digest128,
    segments: Vec<SegmentId>,
    left_out: LeftOut,
    files: usize,
    admitted: usize,
    embedded: usize,
    awaiting_publication: usize,
    /// Reverse path order, so consuming the next path does not shift the rest.
    pending: Vec<(Vec<u8>, ContentKey)>,
}

aft_store::heap_bytes_of_fields!(FillQueue {
    text,
    parse_gaps,
    segments,
    left_out,
    files,
    admitted,
    embedded,
    awaiting_publication,
    pending
});

fn vector_membership(loaded: &Loaded) -> Vec<SegmentId> {
    loaded
        .shared
        .iter()
        .flat_map(|shared| shared.segments().map(|segment| segment.id()))
        .collect()
}

impl FillQueue {
    fn matches(
        &self,
        view: &CheckoutView,
        loaded: &Loaded,
        denied: Option<&ReadDeny>,
        hold_notes: bool,
    ) -> bool {
        self.text == view.text_generation()
            && self.parse_gaps == view.parse_gaps_identity()
            && self.segments == vector_membership(loaded)
            && self.left_out.is_for(denied)
            && self.left_out.holds_notes() == hold_notes
    }

    fn survey(
        view: &CheckoutView,
        loaded: &Loaded,
        max_files: usize,
        denied: Option<&ReadDeny>,
        hold_notes: bool,
    ) -> Result<Self, DataError> {
        #[cfg(test)]
        FILL_SURVEYS.with(|surveys| surveys.set(surveys.get() + 1));
        let index = loaded.shared.as_deref().map(SharedVectorIndex::index);
        let mut queue = Self {
            text: view.text_generation(),
            parse_gaps: view.parse_gaps_identity(),
            segments: vector_membership(loaded),
            left_out: LeftOut::new(denied, view.root()).holding_notes(hold_notes),
            files: 0,
            admitted: 0,
            embedded: 0,
            awaiting_publication: 0,
            pending: Vec::new(),
        };
        let state = view.current_state();
        for (record, downloaded) in semantic_paths(state) {
            if queue.left_out.holds(&record.path) {
                continue;
            }
            queue.files += 1;
            // Count all semantic paths for progress, but only inspect maps
            // and keep paths that this fill can work on.
            if queue.admitted == max_files
                || meaning_gap(state, view.planes().callgraph, record, downloaded).is_some()
            {
                continue;
            }
            queue.admitted += 1;
            if !record.kind.has_content() {
                continue;
            }
            let done = if let Some(index) = &index {
                loaded
                    .chunk_map(index, record.content, &record.path)?
                    .is_some_and(|(_, chunks)| {
                        chunks
                            .iter()
                            .all(|chunk| chunk.failed || index.locate(chunk.text).is_some())
                    })
            } else {
                false
            };
            if done {
                queue.embedded += 1;
            } else if downloaded.is_some() && view.awaits_parse_publication(&record.path) {
                queue.awaiting_publication += 1;
            } else {
                queue.pending.push((record.path.to_vec(), record.content));
            }
        }
        queue.pending.reverse();
        Ok(queue)
    }
}

#[cfg(test)]
thread_local! {
    static FILL_SURVEYS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static SURVEY_MAP_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn check_cancelled() -> Result<(), DataError> {
    if crate::executor::current_job_cancelled() {
        return Err(DataError::Cancelled);
    }
    Ok(())
}

/// Waits up to [`WRITER_WAIT`] for the family's writer.
fn writer(family: &Family) -> Result<WriteSession<'_>, DataError> {
    let deadline = Instant::now() + WRITER_WAIT;
    loop {
        check_cancelled()?;
        if let Some(session) = family.try_write().map_err(store_error)? {
            return Ok(session);
        }
        if Instant::now() >= deadline {
            return Err(DataError::Busy(format!(
                "another process held the store's writer for over {} s",
                WRITER_WAIT.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl VectorPlane {
    /// Embeds the chunks the checkout's current files need and no checkout
    /// has embedded: within the first `semantic.max_files` files meaning
    /// search applies to, in path order, each file whose chunk map is
    /// missing or has chunks with neither a vector nor a recorded failure.
    /// Each file is read from disk and cut into today's chunks; only texts
    /// with no stored vector are sent to `embed`, in batches of
    /// `budget.max_batch`. Files are published in rounds, each as one new
    /// segment in a generation that changes no checkout's state, and
    /// `progress` hears after each round.
    ///
    /// A file whose bytes no longer match the checkout's state is left for
    /// the next fill. A text the embedder refuses is recorded as failed
    /// with its reason, and a file that cannot be cut is recorded with
    /// why; neither is tried again under this model. When `embed` fails,
    /// the fill publishes the files it finished and stops, reporting the
    /// error; the rest stay pending.
    ///
    /// # Errors
    ///
    /// When the store cannot be read or written, or the embedder returns
    /// vectors of another dimension than the model's.
    pub fn fill(
        &self,
        embed: &mut dyn FnMut(Vec<String>) -> Result<Vec<Vec<f32>>, String>,
        budget: FillBudget,
        progress: &mut dyn FnMut(FillProgress),
    ) -> Result<FillReport, DataError> {
        self.fill_rounds(embed, budget, usize::MAX, progress)
    }

    /// Whether the current text view still needs a fill for this plane's
    /// producer. Keep any new survey so the fill can reuse it if still current.
    pub(super) fn fill_waiting(&self) -> Result<bool, DataError> {
        // Loading a new snapshot can need a lease file even before the
        // model loads. A failure there must pause the fill as a write would.
        self.checkout
            .disk_write_attempt(WriteClass::Large, |_| self.survey_for_fill())
    }

    fn survey_for_fill(&self) -> Result<bool, DataError> {
        check_cancelled()?;
        let Some(view) = self.checkout.view() else {
            return Ok(false);
        };
        #[cfg(test)]
        crate::disk_full::inject_for_test(self.checkout.family_dir(), "vector survey")
            .map_err(store_error)?;
        let loaded = self.load()?;
        let denied = self.read_deny.now();
        {
            let cached = self.fill_queue.lock().expect("no panics while holding it");
            if let Some(queue) = cached
                .as_ref()
                .filter(|queue| queue.matches(&view, &loaded, denied.as_ref(), self.notes_held()))
            {
                return Ok(!queue.pending.is_empty());
            }
        }
        let queue = FillQueue::survey(
            &view,
            &loaded,
            self.max_files,
            denied.as_ref(),
            self.notes_held(),
        )?;
        let waiting = !queue.pending.is_empty();
        self.remember_fill_queue(queue);
        Ok(waiting)
    }

    fn remember_fill_queue(&self, queue: FillQueue) {
        *self.fill_queue.lock().expect("no panics while holding it") = Some(queue);
        self.checkout.touch_memory();
    }

    /// [`Self::fill`], stopping after `rounds` rounds; the files it did not
    /// reach are counted in [`FillReport::files_left`]. A running AFT fills
    /// one round per job, so other work on the root runs between rounds.
    ///
    /// # Errors
    ///
    /// As [`Self::fill`].
    pub fn fill_rounds(
        &self,
        embed: &mut dyn FnMut(Vec<String>) -> Result<Vec<Vec<f32>>, String>,
        budget: FillBudget,
        rounds: usize,
        progress: &mut dyn FnMut(FillProgress),
    ) -> Result<FillReport, DataError> {
        self.fill_rounds_with(
            &mut |texts, _| embed(texts),
            budget,
            rounds,
            true,
            None,
            progress,
        )
    }

    /// One round of [`Self::fill_rounds`] that never waits for another fill
    /// of the repository: it takes the repository's fill lock before it
    /// reads or cuts any file, and when another fill holds it, the round
    /// stops at once with [`FillReport::blocked_by_other_fill`] set. A
    /// running AFT's fill pool has few places for every root, and a round
    /// waiting there for minutes held one of them.
    ///
    /// # Errors
    ///
    /// As [`Self::fill`].
    pub(super) fn fill_round_unless_blocked(
        &self,
        embed: &mut dyn FnMut(Vec<String>, bool) -> Result<Vec<Vec<f32>>, String>,
        budget: FillBudget,
        priority: Option<FillPriority<'_>>,
        progress: &mut dyn FnMut(FillProgress),
    ) -> Result<FillReport, DataError> {
        self.fill_rounds_with(embed, budget, 1, false, priority, progress)
    }

    fn fill_rounds_with(
        &self,
        embed: &mut dyn FnMut(Vec<String>, bool) -> Result<Vec<Vec<f32>>, String>,
        budget: FillBudget,
        rounds: usize,
        wait: bool,
        priority: Option<FillPriority<'_>>,
        progress: &mut dyn FnMut(FillProgress),
    ) -> Result<FillReport, DataError> {
        self.checkout
            .disk_write_attempt(WriteClass::Large, |attempt| {
                self.fill_rounds_inner(attempt, embed, budget, rounds, wait, priority, progress)
            })
    }

    fn fill_rounds_inner(
        &self,
        attempt: &mut DiskWrite<'_>,
        embed: &mut dyn FnMut(Vec<String>, bool) -> Result<Vec<Vec<f32>>, String>,
        budget: FillBudget,
        rounds: usize,
        wait: bool,
        priority: Option<FillPriority<'_>>,
        progress: &mut dyn FnMut(FillProgress),
    ) -> Result<FillReport, DataError> {
        check_cancelled()?;
        let mut report = FillReport::default();
        let Some(view) = self.checkout.view() else {
            return Ok(report);
        };
        #[cfg(feature = "test-hooks")]
        self.hold_members_for_status_test();
        let parts = self.checkout.vector_parts();
        let model = &self.producer.model;
        let dimensions = model.dimensions as usize;
        let mut loaded = self.load()?;
        let mut denied = self.read_deny.now();
        let previous = self
            .fill_queue
            .lock()
            .expect("no panics while holding it")
            .take();
        let mut queue = match previous {
            Some(queue) if queue.matches(&view, &loaded, denied.as_ref(), self.notes_held()) => {
                queue
            }
            _ => FillQueue::survey(
                &view,
                &loaded,
                self.max_files,
                denied.as_ref(),
                self.notes_held(),
            )?,
        };
        report.files = queue.files;
        report.files_admitted = queue.admitted;
        report.files_already_embedded = queue.embedded;
        report.files_awaiting_publication = queue.awaiting_publication;
        report.files_queued = queue.pending.len();
        #[cfg(all(
            any(test, feature = "test-support"),
            feature = "wasm-grammars",
            feature = "test-hooks",
            not(all(target_os = "windows", target_arch = "aarch64"))
        ))]
        super::test_gates::arrive(view.root(), super::test_gates::Point::FillSurvey);
        let per_vector = VectorSectionsBuilder::bytes_per_vector(dimensions);
        let overlay: std::collections::BTreeSet<_> =
            priority.as_ref().map_or_else(Default::default, |_| {
                view.changed_paths().into_iter().collect()
            });
        let urgent = |path: &[u8]| {
            priority.as_ref().is_some_and(|policy| {
                path_was_changed(policy.changed, path) || path_was_changed(&overlay, path)
            })
        };
        if priority
            .as_ref()
            .is_some_and(|policy| !policy.changed.is_empty() || !overlay.is_empty())
        {
            // The queue is consumed from the end. Move changed files there
            // without changing their order within either group.
            queue.pending.sort_by_cached_key(|(path, _)| urgent(path));
        }
        let mut files_done = 0;
        let mut rounds_run = 0;
        let mut reusable = rounds == 1;
        if rounds > 0 && queue.pending.is_empty() {
            self.maybe_merge(attempt, &mut loaded, None, &mut report)?;
            reusable &= report.merges == 0;
        }
        while !queue.pending.is_empty() {
            let urgent_round = queue.pending.last().is_some_and(|(path, _)| urgent(path));
            let can_wait = priority.is_some() && !urgent_round;
            if can_wait
                && priority
                    .as_ref()
                    .is_some_and(|policy| policy.battery_paused)
            {
                report.waiting_for_power = true;
                report.files_left += queue.pending.len();
                break;
            }
            if rounds_run == rounds {
                report.files_left += queue.pending.len();
                break;
            }
            rounds_run += 1;

            // A round that may not wait takes the fill lock first, and reads
            // what other fills published before it, as a waiting round does
            // once it has the lock.
            let mut early_lock = None;
            if !wait {
                let Some(lock) = FillLock::try_take(self.checkout.family_dir())? else {
                    report.blocked_by_other_fill = true;
                    report.files_left += queue.pending.len();
                    break;
                };
                early_lock = Some(lock);
                loaded = self.load()?;
                reusable &= queue.segments == vector_membership(&loaded);
            }

            // Links can have moved and the setting can have changed since the
            // files were listed.
            denied = self.read_deny.now();
            let mut left_out =
                LeftOut::new(denied.as_ref(), parts.root).holding_notes(self.notes_held());

            // Cut the round's files, and collect the texts no segment holds:
            // those the old meaning index has vectors for, and the rest,
            // which are embedded.
            let mut round = Vec::new();
            let mut wanted: Vec<(TextDigest, String)> = Vec::new();
            let mut imported: HashMap<TextDigest, Vec<f32>> = HashMap::new();
            {
                let index = loaded.shared.as_deref().map(SharedVectorIndex::index);
                let stored = |digest: &TextDigest| {
                    index
                        .as_ref()
                        .is_some_and(|index| index.locate(*digest).is_some())
                };
                let mut seen = HashSet::new();
                while round.len() < budget.files_per_round.max(1)
                    && (wanted.len() + imported.len()).saturating_mul(per_vector) < ROUND_BYTES
                    && queue
                        .pending
                        .last()
                        .is_some_and(|(path, _)| urgent(path) == urgent_round)
                {
                    check_cancelled()?;
                    let Some((path, content)) = queue.pending.pop() else {
                        break;
                    };
                    if left_out.holds(&path) {
                        files_done += 1;
                        continue;
                    }
                    let started = Instant::now();
                    let bytes = native_path(&path)
                        .map(|relative| crate::project_content::read_for(parts.root, relative));
                    report.read_ms += elapsed_ms(started);
                    let bytes = match bytes {
                        Some(Ok(bytes)) if ContentKey::of(&bytes) == content => bytes,
                        _ => {
                            report.files_changed += 1;
                            files_done += 1;
                            continue;
                        }
                    };
                    let started = Instant::now();
                    let cut = if let Some(language) = downloaded_language(&path) {
                        cut_stored(&view, &path, language, &bytes, self.producer.caps)?
                    } else {
                        cut_file(parts.root, &path, &bytes, self.producer.caps)
                    };
                    report.chunk_ms += elapsed_ms(started);
                    let chunks = match cut {
                        Cut::Failed(reason) => Err(reason),
                        Cut::Chunks(chunks) => {
                            let digests: Vec<TextDigest> = chunks
                                .iter()
                                .map(|chunk| TextDigest::of(chunk.text.as_bytes()))
                                .collect();
                            let mut old = Vec::new();
                            if digests.iter().any(|digest| !stored(digest)) {
                                let started = Instant::now();
                                old = self.old_vectors(&path, &bytes, &chunks);
                                report.import_ms += elapsed_ms(started);
                            }
                            Ok(chunks
                                .into_iter()
                                .zip(digests)
                                .enumerate()
                                .map(|(at, (chunk, digest))| {
                                    report.chunks += 1;
                                    if stored(&digest) {
                                        report.chunks_reused += 1;
                                    } else if seen.insert(digest) {
                                        match old
                                            .get_mut(at)
                                            .and_then(Option::take)
                                            .filter(|vector| vector.len() == dimensions)
                                        {
                                            Some(vector) => {
                                                imported.insert(digest, vector);
                                            }
                                            None => wanted.push((digest, chunk.text.clone())),
                                        }
                                    }
                                    (digest, chunk)
                                })
                                .collect())
                        }
                    };
                    round.push(RoundFile {
                        path,
                        content,
                        chunks,
                    });
                }
            }

            // Wait for any other fill of the repository to publish, then
            // leave out what it published: its texts' vectors, and the files
            // whose chunk maps it finished.
            let round_lock = if early_lock.is_some() {
                early_lock.take()
            } else if wanted.is_empty() && imported.is_empty() {
                None
            } else {
                let started = Instant::now();
                let waiting = FillProgress {
                    files_done,
                    files_total: report.files_queued,
                    chunks_embedded: report.chunks_embedded,
                    chunks_imported: report.chunks_imported,
                    waiting: true,
                    stored_at_ms: None,
                };
                let lock = FillLock::take(self.checkout.family_dir(), &mut || progress(waiting))?;
                report.wait_ms += elapsed_ms(started);
                loaded = self.load()?;
                reusable &= queue.segments == vector_membership(&loaded);
                progress(FillProgress {
                    waiting: false,
                    ..waiting
                });
                Some(lock)
            };
            let current = Arc::clone(&loaded);
            let index = current.shared.as_deref().map(SharedVectorIndex::index);
            let stored = |digest: &TextDigest| {
                index
                    .as_ref()
                    .is_some_and(|index| index.locate(*digest).is_some())
            };
            let asked = wanted.len() + imported.len();
            wanted.retain(|(digest, _)| !stored(digest));
            imported.retain(|digest, _| !stored(digest));
            let left = wanted.len() + imported.len();
            report.chunks_reused += asked - left;
            if asked > left {
                if let Some(index) = &index {
                    let mut kept = Vec::with_capacity(round.len());
                    for file in round {
                        let done = current
                            .chunk_map(index, file.content, &file.path)?
                            .is_some_and(|(_, chunks)| {
                                chunks
                                    .iter()
                                    .all(|chunk| chunk.failed || stored(&chunk.text))
                            });
                        if done {
                            report.files_filled_elsewhere += 1;
                            files_done += 1;
                        } else {
                            kept.push(file);
                        }
                    }
                    round = kept;
                }
            }

            // Embed each remaining text once. Only fills take the family fill
            // lock, so it can span the backend call without blocking readers.
            report.chunks_imported += imported.len();
            let mut vectors: HashMap<TextDigest, Vec<f32>> = imported;
            let mut refused: HashMap<TextDigest, String> = HashMap::new();
            let mut includes_notes = round.iter().any(|file| document_notes::is_note(&file.path));
            let started = Instant::now();
            while !wanted.is_empty() {
                check_cancelled()?;
                // The texts can have waited for another fill or for earlier
                // batches. Forget those that only files denied by now hold.
                let remove_notes = includes_notes && self.notes_held();
                if remove_notes || !self.read_deny.is_still(denied.as_ref()) {
                    denied = self.read_deny.now();
                    let mut left_out =
                        LeftOut::new(denied.as_ref(), parts.root).holding_notes(remove_notes);
                    round.retain(|file| !left_out.holds(&file.path));
                    includes_notes = round.iter().any(|file| document_notes::is_note(&file.path));
                    let needed: HashSet<TextDigest> = round
                        .iter()
                        .filter_map(|file| file.chunks.as_ref().ok())
                        .flatten()
                        .map(|(digest, _)| *digest)
                        .collect();
                    wanted.retain(|(digest, _)| needed.contains(digest));
                    continue;
                }
                let sent = wanted.len().min(budget.max_batch.max(1));
                let batch = &wanted[..sent];
                report.embed_calls += 1;
                let texts = batch.iter().map(|(_, text)| text.clone()).collect();
                let embedded = {
                    let live = Arc::clone(&self.read_deny);
                    let checked = denied.clone();
                    let notes = includes_notes.then(|| Arc::clone(&self.hold_notes));
                    let _only_while = read_deny::send_only_while(move || {
                        live.is_still(checked.as_ref())
                            && !notes.as_ref().is_some_and(|notes| {
                                notes.load(std::sync::atomic::Ordering::Acquire)
                            })
                    });
                    execute_build_embedding_batch(texts, &mut |texts| embed(texts, can_wait))
                };
                let rows = match embedded {
                    Ok(rows) => rows,
                    Err(error) if error.contains(read_deny::NOT_SENT) => continue,
                    Err(error) => {
                        report.error = Some(error);
                        break;
                    }
                };
                for ((digest, _), row) in batch.iter().zip(rows) {
                    match row {
                        BuildEmbeddingRow::Embedded { vector, .. } => {
                            if vector.len() != dimensions {
                                return Err(DataError::Store(format!(
                                    "the embedder returned {} dimensions; the model has {dimensions}",
                                    vector.len()
                                )));
                            }
                            vectors.insert(*digest, vector);
                            report.chunks_embedded += 1;
                        }
                        BuildEmbeddingRow::Skipped { reason, .. } => {
                            refused.insert(*digest, reason);
                            report.chunks_refused += 1;
                        }
                    }
                }
                wanted.drain(..sent);
            }
            report.embed_ms += elapsed_ms(started);

            // Publish every file whose texts all have a vector or a refusal.
            let mut builder = VectorSectionsBuilder::new(model.clone()).map_err(store_error)?;
            for (digest, vector) in &vectors {
                builder.add_vector(*digest, vector).map_err(store_error)?;
            }
            let mut filled = 0;
            for file in &round {
                let details = match &file.chunks {
                    Err(reason) => {
                        report.files_failed += 1;
                        builder
                            .add_chunk_map_with_details(
                                map_content(file.content, &file.path),
                                &file.path,
                                &[],
                                FileDetails {
                                    failure: Some(reason.clone()),
                                    chunks: Vec::new(),
                                },
                            )
                            .map_err(store_error)?;
                        filled += 1;
                        continue;
                    }
                    Ok(chunks) => chunks,
                };
                let resolved = details.iter().all(|(digest, _)| {
                    stored(digest) || vectors.contains_key(digest) || refused.contains_key(digest)
                });
                if !resolved {
                    report.files_left += 1;
                    continue;
                }
                let mut map = Vec::with_capacity(details.len());
                let mut shown = Vec::with_capacity(details.len());
                for (digest, chunk) in details {
                    let failure = (!stored(digest) && !vectors.contains_key(digest))
                        .then(|| refused[digest].clone());
                    map.push(Chunk {
                        text: *digest,
                        exported: chunk.exported,
                        failed: failure.is_some(),
                    });
                    shown.push(ChunkDetail {
                        failure,
                        ..chunk.detail.clone()
                    });
                }
                builder
                    .add_chunk_map_with_details(
                        map_content(file.content, &file.path),
                        &file.path,
                        &map,
                        FileDetails {
                            failure: None,
                            chunks: shown,
                        },
                    )
                    .map_err(store_error)?;
                filled += 1;
            }
            files_done += filled;
            drop(index);
            let mut stored_at_ms = None;
            if builder.chunk_maps() > 0 || builder.vectors() > 0 {
                let started = Instant::now();
                let (base, generation, bytes) = Self::publish(attempt, &parts, builder)?;
                report.segment_bytes += bytes;
                stored_at_ms = Some(unix_ms());
                report.publish_ms += elapsed_ms(started);
                report.segments_published += 1;
                report.files_filled += filled;
                // Advance over our own publication only, not a publication
                // that might also have changed maps for other queued files.
                reusable &= base == loaded.generation;
                loaded = self.load()?;
                reusable &= loaded.generation == generation;
                attempt.next_phase()?;
                self.maybe_merge(attempt, &mut loaded, round_lock.as_ref(), &mut report)?;
                attempt.next_phase()?;
                reusable &= report.merges == 0;
            }
            progress(FillProgress {
                files_done,
                files_total: report.files_queued,
                chunks_embedded: report.chunks_embedded,
                chunks_imported: report.chunks_imported,
                waiting: false,
                stored_at_ms,
            });
            if report.error.is_some() {
                report.files_left += queue.pending.len();
                break;
            }
        }
        if reusable
            && report.error.is_none()
            && report.files_changed == 0
            && report.files_left == queue.pending.len()
        {
            queue.embedded += report.files_filled + report.files_filled_elsewhere;
            queue.segments = vector_membership(&loaded);
            self.remember_fill_queue(queue);
        }
        Ok(report)
    }

    fn maybe_merge(
        &self,
        attempt: &mut DiskWrite<'_>,
        loaded: &mut Arc<Loaded>,
        round_lock: Option<&FillLock>,
        report: &mut FillReport,
    ) -> Result<(), DataError> {
        let family = self.checkout.family_dir();
        let mut check = MergeCheck::new(family);
        if !self.merge_ready(loaded) {
            check.outcome(MergeOutcome::NotReady);
            return Ok(());
        }
        let taken = if round_lock.is_none() {
            FillLock::try_take(family)?
        } else {
            None
        };
        if round_lock.is_none() && taken.is_none() {
            check.outcome(MergeOutcome::FillLockBusy);
            return Ok(());
        }
        let parts = self.checkout.vector_parts();
        if let Some(snapshot) = &loaded._snapshot {
            let open = loaded.open.values().collect::<Vec<_>>();
            let segments = open.iter().map(|segment| {
                let entry = snapshot
                    .manifest()
                    .segment(segment.id())
                    .expect("loaded segment");
                (segment.as_ref(), entry.len)
            });
            let now = merge_now_ms();
            let live = merge_memory::recall(family, self.producer.model.id(), now);
            // A segment written since the last attempt has no measured size.
            // Counting it as empty can only make a merge look possible, never
            // hide one, so a merge that would fit the remembered sizes always
            // reaches the writer.
            let live_bytes = |segment: &Segment| {
                live.as_ref()
                    .and_then(|live| live.get(&segment.id()).copied())
                    .unwrap_or_default()
            };
            let rejected =
                merge_group(segments, self.merge, now, live_bytes).map_or(true, |group| {
                    let mut candidates = group.candidates(|place| live_bytes(open[place]));
                    choose_merge(&mut candidates, self.merge.budget, group.pressure).is_empty()
                });
            // Confirm only a rejection. A concurrent publication, a damaged
            // manifest, or an unreadable directory leaves the decision to
            // the writer rather than letting an old view veto the merge.
            if rejected
                && parts
                    .family
                    .newest_generation()
                    .is_ok_and(|newest| newest == loaded.generation)
            {
                check.outcome(MergeOutcome::PrecheckRejected);
                return Ok(());
            }
        }
        match self.merge_segments_inner(attempt, &parts, Some(loaded), &mut check) {
            Ok(Some(merged)) => {
                report.merges += 1;
                report.merged_segments += merged.merged;
                report.merge_ms += merged.ms;
                *loaded = self.load()?;
            }
            Ok(None) => {}
            Err(error @ DataError::DiskFull) => return Err(error),
            Err(error) => crate::slog_warn!(
                "data layer could not merge the vector segments of {}: {error}",
                self.checkout.root().display(),
            ),
        }
        Ok(())
    }

    /// Memoize when a second segment ages into eligibility. No timer is
    /// scheduled: another fill or publication checks again, so an idle
    /// checkout can keep some young segments unmerged.
    fn merge_ready(&self, loaded: &Loaded) -> bool {
        if loaded.open.len() <= self.merge.merge_at {
            return false;
        }
        let mut memo = self.merge_due.lock().expect("no panics while holding it");
        let due = match *memo {
            Some((generation, due)) if generation == loaded.generation => due,
            _ => {
                let mut oldest = [u64::MAX; 2];
                for segment in loaded.open.values().filter(|segment| vector_only(segment)) {
                    let created = segment.created_unix_ms();
                    if created < oldest[0] {
                        oldest = [created, oldest[0]];
                    } else if created < oldest[1] {
                        oldest[1] = created;
                    }
                }
                let due = oldest[1].saturating_add(self.merge.grace_ms());
                *memo = Some((loaded.generation, due));
                due
            }
        };
        merge_now_ms() >= due
    }

    /// Publishes `builder` as one new segment, in a generation that
    /// changes no checkout's state. Returns the before and after generations
    /// and the segment's length.
    fn publish(
        attempt: &mut DiskWrite<'_>,
        parts: &VectorParts<'_>,
        builder: VectorSectionsBuilder,
    ) -> Result<(Generation, Generation, u64), DataError> {
        let mut session = writer(parts.family)?;
        let base = session.base().generation();
        let mut pending = session.create_segment().map_err(store_error)?;
        builder.write(pending.writer()).map_err(store_error)?;
        let id = session.finish_segment(pending).map_err(store_error)?;
        check_cancelled()?;
        #[cfg(test)]
        crate::disk_full::inject_for_test(parts.family.dir(), "vector publish")
            .map_err(store_error)?;
        let generation = attempt.publish(
            &mut session,
            &Publication {
                add_segments: vec![id],
                ..Publication::default()
            },
        )?;
        Ok((
            base,
            generation,
            session.base().segment(id).map_or(0, |entry| entry.len),
        ))
    }

    /// Merges a group of this plane's vector segments into one, when the
    /// family holds more than [`MERGE_AT`] for its model (see
    /// [`merge_vector_segments`]). The current states of the family's
    /// checkouts bound in this process, published or not, count among the
    /// readers whose vectors the merge keeps. `None` when nothing was
    /// merged.
    ///
    /// # Errors
    ///
    /// When the store cannot be read or written. If only the final directory
    /// sync runs out of space, the new generation remains published.
    pub fn merge_segments(&self) -> Result<Option<MergeReport>, DataError> {
        self.checkout
            .disk_write_attempt(WriteClass::Large, |attempt| {
                let parts = self.checkout.vector_parts();
                self.merge_segments_inner(
                    attempt,
                    &parts,
                    None,
                    &mut MergeCheck::new(parts.family.dir()),
                )
            })
    }

    fn merge_segments_inner(
        &self,
        attempt: &mut DiskWrite<'_>,
        parts: &VectorParts<'_>,
        loaded: Option<&Loaded>,
        check: &mut MergeCheck<'_>,
    ) -> Result<Option<MergeReport>, DataError> {
        let bound = self.checkout.bound_states();
        let merged = merge_vector_segments(
            attempt,
            parts,
            &self.producer.model,
            &bound,
            self.merge,
            loaded,
            check,
        );
        check.finish_phase();
        let merged = merged?;
        if let Some(report) = &merged {
            crate::slog_debug!(
                "data layer merged vector segments of {}: examined {} segments of the model; merged {} ({} bytes) into one of {} bytes ({} chunk maps, {} vectors; left out {} chunk maps and {} vectors no checkout reaches), {:.0} ms",
                self.checkout.root().display(),
                report.examined,
                report.merged,
                report.merged_bytes,
                report.segment_bytes,
                report.chunk_maps,
                report.vectors,
                report.dropped_chunk_maps,
                report.dropped_vectors,
                report.ms
            );
        }
        Ok(merged)
    }
}

/// When a merge of vector segments runs and how much it copies.
#[derive(Clone, Copy, Debug)]
pub(crate) struct MergeLimits {
    /// Segments of the model that count (see [`MergeLimits::counts`]) the
    /// family must hold more of.
    pub(crate) merge_at: usize,
    /// The vector bytes one merge copies at most.
    pub(crate) budget: usize,
    /// Segments younger than this are left out.
    pub(crate) grace: Duration,
}

impl Default for MergeLimits {
    fn default() -> Self {
        Self {
            merge_at: MERGE_AT,
            budget: ROUND_BYTES,
            grace: MERGE_GRACE,
        }
    }
}

impl MergeLimits {
    fn grace_ms(self) -> u64 {
        u64::try_from(self.grace.as_millis()).unwrap_or(u64::MAX)
    }

    /// Whether a segment with `live_bytes` in use counts towards `merge_at`.
    /// Any two that do fit one merge together. When larger ones counted too, a
    /// family with more than `merge_at` of them merged every small new segment
    /// into a large one, copying the large one's live data each time. Now a
    /// large segment is only rewritten once the small ones merging with it add
    /// up to a quarter of its size (see [`MERGE_SIZE_RATIO`]).
    fn counts(self, live_bytes: usize) -> bool {
        live_bytes <= self.budget / 2
    }
}

/// Whether `segment` holds vectors and nothing else, so no text, record or
/// fragment is read from it.
pub(super) fn vector_only(segment: &Segment) -> bool {
    segment
        .sections()
        .all(|(_, section)| is_vector_section(&section))
}

/// When the grace period of a vector segment is over (see [`VectorReach`]),
/// in milliseconds since the Unix epoch.
pub(super) fn old_at(segment: &Segment) -> u64 {
    let grace = u64::try_from(MERGE_GRACE.as_millis()).unwrap_or(u64::MAX);
    segment.created_unix_ms().saturating_add(grace)
}

/// Whether `segment` holds vectors, with or without other units.
pub(super) fn has_vectors(segment: &Segment) -> bool {
    segment
        .sections()
        .any(|(_, section)| is_vector_section(&section))
}

fn is_vector_section(section: &aft_store::segment::SectionInfo) -> bool {
    aft_store::vector::KNOWN
        .iter()
        .any(|known| known.kind == section.id.kind)
}

/// The time that vector segments' ages are measured at.
pub(super) fn merge_now_ms() -> u64 {
    #[cfg(test)]
    if let Some(now) = MERGE_NOW_MS.with(std::cell::Cell::get) {
        return now;
    }
    unix_ms()
}

#[derive(Clone, Copy)]
struct MergeCandidate {
    place: usize,
    size: u64,
    copy_bytes: usize,
}

fn same_merge_tier(smaller_bytes: u64, next_size: u64) -> bool {
    next_size <= smaller_bytes.saturating_mul(MERGE_SIZE_RATIO)
}

struct MergeGroup {
    eligible: Vec<(usize, u64)>,
    pressure: bool,
}

impl MergeGroup {
    fn candidates(&self, live_bytes: impl Fn(usize) -> usize) -> Vec<MergeCandidate> {
        self.eligible
            .iter()
            .map(|&(place, size)| MergeCandidate {
                place,
                size,
                copy_bytes: live_bytes(place),
            })
            .collect()
    }
}

/// A group starts with two segments within the size ratio. If every sorted
/// adjacent pair fails that test and there is no fan-out pressure, no group
/// can merge even if the vectors that checkouts still use fit the copy budget.
/// `live_bytes` is how much of a segment checkouts still use, or 0 where that
/// is not known.
fn merge_group<'s>(
    segments: impl Iterator<Item = (&'s Segment, u64)>,
    limits: MergeLimits,
    now: u64,
    live_bytes: impl Fn(&Segment) -> usize,
) -> Result<MergeGroup, MergeOutcome> {
    let segments = segments.collect::<Vec<_>>();
    let counts = |place: usize| limits.counts(live_bytes(segments[place].0));
    if (0..segments.len()).filter(|&place| counts(place)).count() <= limits.merge_at {
        return Err(MergeOutcome::InsufficientAgeOrCount);
    }
    let grace = limits.grace_ms();
    let mut eligible = segments
        .iter()
        .enumerate()
        .filter_map(|(place, &(segment, len))| {
            (vector_only(segment) && now.saturating_sub(segment.created_unix_ms()) >= grace)
                .then_some((place, len))
        })
        .collect::<Vec<_>>();
    if eligible.len() < 2 {
        return Err(MergeOutcome::InsufficientAgeOrCount);
    }
    eligible.sort_unstable_by_key(|&(place, len)| (len, place));
    let pressure = eligible.iter().filter(|&&(place, _)| counts(place)).count() > limits.merge_at;
    if !pressure
        && !eligible
            .windows(2)
            .any(|pair| same_merge_tier(pair[0].1, pair[1].1))
    {
        return Err(MergeOutcome::TierRejected);
    }
    Ok(MergeGroup { eligible, pressure })
}

/// Scan candidates in on-disk size order so small edits coalesce before
/// they can make a larger segment worth rewriting. The copy budget counts
/// only live vector bytes, so skip a candidate that doesn't fit rather
/// than assuming every larger file costs more to copy.
fn choose_merge(candidates: &mut [MergeCandidate], budget: usize, pressure: bool) -> Vec<usize> {
    let mut group = Vec::new();
    for (start, first) in candidates.iter().enumerate() {
        if first.copy_bytes > budget {
            continue;
        }
        group.push(first.place);
        let mut size = first.size;
        let mut remaining = budget - first.copy_bytes;
        for next in &candidates[start + 1..] {
            if !same_merge_tier(size, next.size) {
                break;
            }
            if next.copy_bytes <= remaining {
                group.push(next.place);
                size = size.saturating_add(next.size);
                remaining -= next.copy_bytes;
            }
        }
        if group.len() >= 2 {
            return group;
        }
        group.clear();
    }

    // Too many old segments can slow reads even when no tier fits the
    // budget. Merge only the cheapest pair to relieve that pressure.
    if pressure {
        candidates.sort_unstable_by_key(|candidate| {
            (candidate.copy_bytes, candidate.size, candidate.place)
        });
        if let [first, second, ..] = candidates {
            if first
                .copy_bytes
                .checked_add(second.copy_bytes)
                .is_some_and(|cost| cost <= budget)
            {
                group.extend([first.place, second.place]);
            }
        }
    }
    group
}

/// Merges vector segments of `model` into one new segment, when the
/// newest generation holds more than `limits.merge_at` of them that are
/// small enough to merge with each other (see [`MergeLimits::counts`]).
///
/// It groups vector-only segments older than `limits.grace` by file size,
/// starting with the smallest segment that can merge with at least one
/// other within `limits.budget` of reached vector bytes. When more than
/// `limits.merge_at` small ones are eligible but none can be grouped, it
/// tries the cheapest pair. The new segment keeps the maps and vectors readers
/// reach, by the rule in [`VectorReach`]: each chunk map of a
/// checkout's path from the newest segment holding it, and each vector its
/// chunks name from the newest segment holding that. The readers are every
/// checkout state the generation names, and `bound`: the current states of
/// checkouts bound in this process, whose changes not yet published no
/// published state names. Every copied unit is
/// stored with the bytes it had, and the new segment is the newest that
/// holds it, so readers find the same maps and vectors as before. The rest
/// of those segments is what no reader reaches, and leaves with them.
///
/// `None` when there was nothing to merge, or a segment or state of the
/// generation cannot be read by this build (it could need anything).
///
/// # Errors
///
/// When the store cannot be read or written. Nothing is published then.
fn merge_vector_segments(
    attempt: &mut DiskWrite<'_>,
    parts: &VectorParts<'_>,
    model: &ModelIdentity,
    bound: &[CheckoutState],
    limits: MergeLimits,
    loaded: Option<&Loaded>,
    check: &mut MergeCheck<'_>,
) -> Result<Option<MergeReport>, DataError> {
    #[cfg(test)]
    MERGE_WRITER_ATTEMPTS.with(|attempts| attempts.set(attempts.get() + 1));
    let started = Instant::now();
    check.phase(MergePhase::WriterOpenValidation);
    let mut session = writer(parts.family)?;
    let prior = loaded.and_then(|loaded| {
        let snapshot = loaded._snapshot.as_ref()?;
        let shared = loaded.shared.as_ref()?;
        (snapshot.manifest() == session.base()).then_some((snapshot, shared))
    });
    let fresh;
    let opened;
    let vectors;
    let index;
    let (snapshot, ours): (_, Vec<&VectorSegment<'_>>) = if let Some((snapshot, shared)) = prior {
        // The matching lease pins the same immutable files the writer names.
        // The index lends the original validated segment instances and the
        // loaded view has already ruled out other models. The scan rows are
        // rebuilt, not copied; reads of maps and exact vectors still use
        // checksum-verified blocks from the segment reader.
        index = shared.index();
        (snapshot, index.segments().iter().collect())
    } else {
        // If another writer advanced the generation, open and validate the
        // new snapshot as usual, with a small private cache as for a fold.
        fresh = parts.family.snapshot().map_err(store_error)?;
        let entries = fresh.manifest().segments();
        let copying = Arc::new(BlockCache::new(16 << 20));
        let mut segments = Vec::with_capacity(entries.len());
        for entry in entries {
            match fresh.open_segment(entry.id, &parts.known, Arc::clone(&copying)) {
                Ok(segment) => segments.push(segment),
                Err(error) if error.is_unusable_file() => return Ok(None),
                Err(error) => return Err(store_error(error)),
            }
        }
        opened = segments;
        vectors = opened
            .iter()
            .map(|segment| VectorSegment::open(segment).map_err(store_error))
            .collect::<Result<Vec<_>, _>>()?;
        (
            &fresh,
            vectors
                .iter()
                .flatten()
                .filter(|segment| segment.model() == model)
                .collect(),
        )
    };
    let mut report = MergeReport {
        examined: ours.len(),
        ..MergeReport::default()
    };
    let now = merge_now_ms();
    let manifest = snapshot.manifest();
    let lengths = || {
        ours.iter().map(|vectors| {
            let segment = vectors.segment();
            let entry = manifest
                .segment(segment.id())
                .expect("opened under this manifest");
            (segment, entry.len)
        })
    };
    // Settles what it can before reading what every checkout still uses.
    if let Err(outcome) = merge_group(lengths(), limits, now, |_| 0) {
        check.outcome(outcome);
        return Ok(None);
    }
    check.phase(MergePhase::ReachabilitySelection);

    // The newest holder of each chunk map and vector of the model.
    let mut maps = HashMap::new();
    let mut texts = HashMap::new();
    for (place, segment) in ours.iter().enumerate() {
        for key in segment.chunk_map_keys().map_err(store_error)? {
            maps.insert(key, place);
        }
        for text in segment.texts().map_err(store_error)? {
            texts.insert(text, place);
        }
    }
    // What the readers reach, by holder.
    let mut reached_maps = HashMap::<usize, Vec<(ContentKey, Vec<u8>)>>::new();
    let mut reached_texts = HashMap::<usize, HashSet<TextDigest>>::new();
    let mut reach_text = |text| {
        if let Some(&holder) = texts.get(&text) {
            reached_texts.entry(holder).or_default().insert(text);
        }
    };
    for segment in &ours {
        visit_young_map_texts(
            segment.segment(),
            segment,
            now,
            limits.grace_ms(),
            &mut reach_text,
        )?;
    }
    let mut asked = HashSet::new();
    let mut reach = |state: &CheckoutState| {
        for record in state.paths() {
            if !record.kind.has_content() {
                continue;
            }
            let key = ChunkMapKey::new(map_content(record.content, &record.path), &record.path);
            if !asked.insert(key) {
                continue;
            }
            let Some(&holder) = maps.get(&key) else {
                continue;
            };
            let chunks = ours[holder]
                .chunk_map(map_content(record.content, &record.path), &record.path)
                .map_err(store_error)?
                .unwrap_or_default();
            reached_maps.entry(holder).or_default().push((
                map_content(record.content, &record.path),
                record.path.to_vec(),
            ));
            for chunk in chunks {
                reach_text(chunk.text);
            }
        }
        Ok::<_, DataError>(())
    };
    // One state at a time: a repository can have hundreds of checkouts, and
    // the states of a large one take gigabytes together.
    for state_ref in snapshot.manifest().checkouts() {
        match snapshot.checkout_state(state_ref.checkout) {
            Ok(Some(state)) => reach(&state)?,
            Ok(None) => {}
            Err(error) if error.is_unusable_file() => return Ok(None),
            Err(error) => return Err(store_error(error)),
        }
    }
    for state in bound {
        reach(state)?;
    }

    let per_vector = VectorSectionsBuilder::bytes_per_vector(model.dimensions as usize);
    let live: merge_memory::LiveBytes = ours
        .iter()
        .enumerate()
        .map(|(place, segment)| {
            let vectors = reached_texts.get(&place).map_or(0, HashSet::len);
            (segment.segment().id(), vectors.saturating_mul(per_vector))
        })
        .collect();
    let chosen =
        merge_group(lengths(), limits, now, |segment| live[&segment.id()]).and_then(|group| {
            let mut candidates = group.candidates(|place| live[&ours[place].segment().id()]);
            let taken = choose_merge(&mut candidates, limits.budget, group.pressure);
            if taken.is_empty() {
                Err(MergeOutcome::BudgetRejected)
            } else {
                Ok(taken)
            }
        });
    let mut taken = match chosen {
        Ok(taken) => taken,
        Err(outcome) => {
            merge_memory::remember(parts.family.dir(), model.id(), now, live);
            check.outcome(outcome);
            return Ok(None);
        }
    };
    check.phase(MergePhase::CopyPublish);
    taken.sort_unstable();

    let mut builder = VectorSectionsBuilder::new(model.clone()).map_err(store_error)?;
    for &place in &taken {
        let segment = ours[place];
        let maps_here = reached_maps.remove(&place).unwrap_or_default();
        report.dropped_chunk_maps += usize::try_from(segment.chunk_map_count())
            .unwrap_or(usize::MAX)
            .saturating_sub(maps_here.len());
        for (content, path) in maps_here {
            let chunks = segment
                .chunk_map(content, &path)
                .map_err(store_error)?
                .ok_or_else(|| DataError::Store("a listed chunk map is missing".to_string()))?;
            match segment.chunk_details(content, &path).map_err(store_error)? {
                Some(details) => builder
                    .add_chunk_map_with_details(content, &path, &chunks, details)
                    .map_err(store_error)?,
                None => builder.add_chunk_map(content, &path, &chunks),
            }
        }
        let texts_here = reached_texts.remove(&place).unwrap_or_default();
        report.dropped_vectors += usize::try_from(segment.len())
            .unwrap_or(usize::MAX)
            .saturating_sub(texts_here.len());
        for text in texts_here {
            let ordinal = segment
                .find(text)
                .map_err(store_error)?
                .ok_or_else(|| DataError::Store("a listed vector is missing".to_string()))?;
            builder
                .add_vector(text, &segment.vector(ordinal).map_err(store_error)?)
                .map_err(store_error)?;
        }
        report.merged += 1;
        report.merged_bytes += manifest
            .segment(segment.segment().id())
            .expect("victim from manifest")
            .len;
    }
    report.chunk_maps = builder.chunk_maps();
    report.vectors = builder.vectors();
    let mut pending = session.create_segment().map_err(store_error)?;
    builder.write(pending.writer()).map_err(store_error)?;
    let id = session.finish_segment(pending).map_err(store_error)?;
    check_cancelled()?;
    attempt.publish(
        &mut session,
        &Publication {
            add_segments: vec![id],
            remove_segments: taken
                .iter()
                .map(|&place| ours[place].segment().id())
                .collect(),
            ..Publication::default()
        },
    )?;
    report.segment_bytes = session.base().segment(id).map_or(0, |entry| entry.len);
    // A reader still holding the older generation keeps its files.
    match session.reclaim() {
        Ok(reclaimed) => {
            report.reclaimed_files =
                reclaimed.removed_segments + reclaimed.removed_states + reclaimed.removed_manifests;
        }
        Err(error) => report.reclaim_error = Some(error.to_string()),
    }
    report.ms = elapsed_ms(started);
    check.finish_phase();
    check.committed(&report);
    Ok(Some(report))
}

/// Sets the time [`merge_now_ms`] tells on this thread.
#[cfg(test)]
pub(crate) fn set_clock_for_test(now: Option<u64>) {
    MERGE_NOW_MS.with(|clock| clock.set(now));
}

#[cfg(test)]
thread_local! {
    static MERGE_WRITER_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static MERGE_NOW_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// A young chunk map can belong to another process's unpublished edit and
/// reuse vectors from older segments. Protect those vectors even when no
/// published or locally bound checkout names the map.
fn visit_young_map_texts(
    segment: &Segment,
    vectors: &VectorSegment<'_>,
    now: u64,
    grace: u64,
    mut visit: impl FnMut(TextDigest),
) -> Result<(), DataError> {
    if now.saturating_sub(segment.created_unix_ms()) < grace {
        for ordinal in 0..vectors.chunk_map_count() {
            for chunk in vectors.chunk_map_at(ordinal).map_err(store_error)? {
                visit(chunk.text);
            }
        }
    }
    Ok(())
}

/// The vector units of one generation's segments and where readers find each:
/// for a member of a checkout's state, under each model, the newest segment
/// holding the member's chunk map, and for each chunk of that map the newest
/// segment holding its text's vector.
///
/// A segment whose vectors and maps no member reaches can be retired once it
/// is past the grace period. Segments without vector sections are left to the
/// other planes' rules.
pub(super) struct VectorReach<'s> {
    opened: Vec<Option<VectorSegment<'s>>>,
    /// Newest holders, by model.
    maps: HashMap<(ModelId, ChunkMapKey), usize>,
    texts: HashMap<(ModelId, TextDigest), usize>,
    models: Vec<ModelId>,
    /// Segments within the grace period, and those a chunk map in one of
    /// them reads vectors from: they may belong to unpublished changes in
    /// another process.
    young: Vec<bool>,
}

impl<'s> VectorReach<'s> {
    /// `segments` are one generation's, in manifest order.
    ///
    /// # Errors
    ///
    /// When a segment cannot be read.
    pub(super) fn open(
        segments: impl IntoIterator<Item = &'s Segment>,
        now: u64,
    ) -> Result<Self, DataError> {
        let segments = segments.into_iter().collect::<Vec<_>>();
        let opened = segments
            .iter()
            .map(|segment| VectorSegment::open(segment).map_err(store_error))
            .collect::<Result<Vec<_>, _>>()?;
        let mut maps = HashMap::new();
        let mut texts = HashMap::new();
        let mut models = Vec::new();
        let mut young = vec![false; segments.len()];
        let grace = u64::try_from(MERGE_GRACE.as_millis()).unwrap_or(u64::MAX);
        for (position, opened) in opened.iter().enumerate() {
            let Some(vectors) = opened else {
                continue;
            };
            young[position] = now.saturating_sub(segments[position].created_unix_ms()) < grace;
            let model = vectors.model().id();
            if !models.contains(&model) {
                models.push(model);
            }
            for key in vectors.chunk_map_keys().map_err(store_error)? {
                maps.insert((model, key), position);
            }
            for text in vectors.texts().map_err(store_error)? {
                texts.insert((model, text), position);
            }
        }
        for (position, vectors) in opened.iter().enumerate() {
            if let Some(vectors) = vectors {
                let model = vectors.model().id();
                visit_young_map_texts(segments[position], vectors, now, grace, |text| {
                    if let Some(&holder) = texts.get(&(model, text)) {
                        young[holder] = true;
                    }
                })?;
            }
        }
        Ok(Self {
            opened,
            maps,
            texts,
            models,
            young,
        })
    }

    /// Whether the grace period keeps the segment at `position`, whoever
    /// reads it.
    pub(super) fn is_young(&self, position: usize) -> bool {
        self.young[position]
    }

    /// Marks in `needed` the segments the members of `state` reach. A chunk
    /// map already in `asked` is passed over.
    ///
    /// # Errors
    ///
    /// When a segment cannot be read.
    pub(super) fn mark(
        &self,
        state: &CheckoutState,
        asked: &mut HashSet<ChunkMapKey>,
        needed: &mut [bool],
    ) -> Result<(), DataError> {
        if self.maps.is_empty() {
            return Ok(());
        }
        for record in state.paths() {
            if !record.kind.has_content() {
                continue;
            }
            let key = ChunkMapKey::new(map_content(record.content, &record.path), &record.path);
            if !asked.insert(key) {
                continue;
            }
            for model in &self.models {
                let Some(&holder) = self.maps.get(&(*model, key)) else {
                    continue;
                };
                needed[holder] = true;
                let chunks = self.opened[holder]
                    .as_ref()
                    .expect("a map holder has vector sections")
                    .chunk_map(map_content(record.content, &record.path), &record.path)
                    .map_err(store_error)?
                    .unwrap_or_default();
                for chunk in chunks {
                    if let Some(&text_holder) = self.texts.get(&(*model, chunk.text)) {
                        needed[text_holder] = true;
                    }
                }
            }
        }
        Ok(())
    }
}

/// Which of `segments` (one generation's, in manifest order) the rule of
/// [`VectorReach`] keeps for the members of `states`.
#[cfg(test)]
pub(crate) fn needed_vector_segments(
    segments: &[&Segment],
    states: &[&CheckoutState],
    now: u64,
) -> Result<Vec<bool>, DataError> {
    let reach = VectorReach::open(segments.iter().copied(), now)?;
    let mut needed = reach.young.clone();
    let mut asked = HashSet::new();
    for state in states {
        reach.mark(state, &mut asked, &mut needed)?;
    }
    Ok(needed)
}

aft_store::heap_bytes_of_fields!(Coverage {
    skipped_parses,
    files,
    files_embedded,
    files_too_large,
    files_failed,
    cloud_only,
    pending,
    past_cap,
    chunks,
    chunks_embedded,
    chunks_failed,
});
impl aft_store::heap::HeapBytes for Loaded {
    fn heap_bytes(&self, seen: &mut aft_store::heap::Seen) -> usize {
        let Self {
            generation,
            vectors_from,
            _snapshot,
            // Counted once for the process ([`stored_vectors_memory`]).
            vectors: _,
            other,
        } = self;
        generation.heap_bytes(seen)
            + vectors_from.heap_bytes(seen)
            + _snapshot.heap_bytes(seen)
            + other.heap_bytes(seen)
    }
}
aft_store::heap_bytes_of_fields!(Members {
    memory_epoch,
    view,
    parse_gaps,
    vectors_from,
    left_out,
    files,
    count,
    coverage,
    past_cap_outside_closed_data,
    prepared,
});

impl VectorPlane {
    /// What the plane holds in memory, measured as the [`aft_store::heap`]
    /// module describes: the snapshot of the generation it loaded last and the
    /// members it built for the view searched last. What it reads the
    /// generation's vectors through is shared with other checkouts' planes and
    /// counted once for the process ([`stored_vectors_memory`]), as is the
    /// block cache that holds the vectors themselves. The checkout the
    /// plane belongs to is counted with the checkout, not here. The old
    /// meaning index, once a fill opened it, adds its index of files and
    /// rows.
    pub(crate) fn memory(&self, seen: &mut aft_store::heap::Seen) -> usize {
        use aft_store::heap::HeapBytes as _;
        let Self {
            checkout: _,
            producer: Producer { model, .. },
            max_files: _,
            read_deny: _,
            hold_notes: _,
            loaded,
            members,
            coverage_rebuild: _,
            fill_queue,
            old,
            merge: _,
            merge_due: _,
        } = self;
        model.heap_bytes(seen)
            + loaded.heap_bytes(seen)
            + members.heap_bytes(seen)
            + fill_queue.heap_bytes(seen)
            + old.heap_bytes(seen)
    }
}

#[cfg(test)]
mod tests {
    mod compaction;
    mod list_size;
    mod shared_vectors;
    mod survey_reuse;

    use std::collections::BTreeSet;

    use aft_store::ids::{Digest128, FamilyId};

    use super::*;

    #[cfg(feature = "wasm-grammars")]
    #[test]
    fn grammar_outline_only_files_are_not_admitted_to_meaning_search() {
        for path in ["design.sv", "header.svh", "design.v", "header.vh"] {
            assert_eq!(downloaded_language(path.as_bytes()), Some("systemverilog"));
            assert!(!is_semantic_indexed_extension(Path::new(path)));
            assert!(!is_semantic_path(path.as_bytes()));
        }
        assert!(is_semantic_path(b"design.luau"));
        assert!(is_semantic_path(b"shader.hlsl"));
        assert!(is_semantic_path(b"common.hlsli"));
    }
    use crate::data_layer::checkout::DataLayer;
    use crate::semantic_index::SemanticIndex;

    const DIMENSIONS: usize = 16;

    fn family() -> FamilyId {
        FamilyId::from_digest(Digest128::of(b"vector plane tests"))
    }

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn producer() -> Producer {
        Producer {
            model: ModelIdentity {
                name: "test/hashed".to_string(),
                revision: "1".to_string(),
                dimensions: DIMENSIONS as u32,
                normalized: false,
                text_template: TEXT_TEMPLATE,
                chunk_template: 2,
            },
            caps: EmbedTextCaps::default(),
            fastembed: false,
            synapse_default_pin: None,
        }
    }

    /// Every text's vector follows from its digest. About one text in four
    /// gets one shared vector, so equal scores occur across files and
    /// within one, and their order is tested too.
    fn vector_of(text: &str) -> Vec<f32> {
        let hash = blake3::hash(text.as_bytes());
        let bytes = hash.as_bytes();
        if bytes[0].is_multiple_of(4) {
            return (0..DIMENSIONS).map(|i| 0.25 + i as f32 / 32.0).collect();
        }
        (0..DIMENSIONS)
            .map(|i| (f32::from(bytes[i]) - 127.5) / 50.0)
            .collect()
    }

    /// An embedder that records every text it is sent.
    #[derive(Default)]
    struct Recorder {
        texts: Vec<String>,
    }

    impl Recorder {
        fn embed(&mut self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, String> {
            let vectors = texts.iter().map(|text| vector_of(text)).collect();
            self.texts.extend(texts);
            Ok(vectors)
        }
    }

    /// Fills `plane` with `recorder`, one round per `files_per_round`.
    fn fill(plane: &VectorPlane, recorder: &mut Recorder, files_per_round: usize) -> FillReport {
        plane
            .fill(
                &mut |texts| recorder.embed(texts),
                FillBudget {
                    max_batch: 5,
                    files_per_round,
                },
                &mut |_| {},
            )
            .unwrap()
    }

    fn publish_vectors(
        checkout: &Checkout,
        vectors: VectorSectionsBuilder,
    ) -> Result<(), DataError> {
        checkout.disk_write_attempt(WriteClass::Large, |attempt| {
            VectorPlane::publish(attempt, &checkout.vector_parts(), vectors).map(|_| ())
        })
    }

    #[test]
    fn disk_full_vector_manifest_sync_stops_after_first_visible_round() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        project(root.path());
        let checkout = bind(store.path(), root.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        let family = checkout.vector_parts().family;
        let before = family.newest_generation().unwrap();
        let _space = crate::disk_full::free_bytes_for_test(store.path(), Some(100));
        let budget = FillBudget {
            max_batch: 5,
            files_per_round: 1,
        };
        let mut recorder = Recorder::default();
        let result = aft_store::family::with_manifest_sync_error_for_test(
            super::super::checkout::publication_tests::disk_full_sync_error(),
            || plane.fill_rounds(&mut |texts| recorder.embed(texts), budget, 3, &mut |_| {}),
        );
        assert!(matches!(result, Err(DataError::DiskFull)), "{result:?}");
        assert_eq!(family.newest_generation().unwrap(), before.next());
        let coverage = plane.coverage(&checkout.view().unwrap()).unwrap();
        assert_eq!(coverage.files_embedded, 1);
        assert!(!coverage.complete());
        assert!(checkout.disk_paused(WriteClass::Large));
        assert!(matches!(
            plane.fill_waiting(),
            Err(DataError::DiskFullWaiting)
        ));
    }

    #[test]
    fn disk_full_vector_publication_reclaims_and_defers_fills_and_merges_until_growth() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        project(root.path());
        let checkout = bind(store.path(), root.path());
        let parts = checkout.vector_parts();
        let before = parts.family.snapshot().unwrap();
        let generation = before.generation();
        let live = before
            .manifest()
            .segments()
            .iter()
            .map(|entry| format!("{}.seg", entry.id))
            .collect::<BTreeSet<_>>();
        drop(before);
        let retired = std::fs::read_dir(parts.family.dir().join("segments"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| !live.contains(path.file_name().unwrap().to_str().unwrap()))
            .collect::<Vec<_>>();
        assert!(
            !retired.is_empty(),
            "the text-first generation left a retired segment"
        );
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        let space = crate::disk_full::free_bytes_for_test(store.path(), Some(100));
        let full = crate::disk_full::fail_write_for_test(store.path(), "vector publish");
        let mut recorder = Recorder::default();
        let budget = FillBudget {
            max_batch: 5,
            files_per_round: 100,
        };
        let error = plane
            .fill(&mut |texts| recorder.embed(texts), budget, &mut |_| {})
            .unwrap_err();
        assert!(matches!(error, DataError::DiskFull));
        assert!(
            retired.iter().all(|path| !path.exists()),
            "the failed vector publication ran reclaim"
        );
        assert_eq!(parts.family.newest_generation().unwrap(), generation);
        drop(full);
        recorder.texts.clear();
        for _ in 0..3 {
            assert!(matches!(
                plane.fill(&mut |texts| recorder.embed(texts), budget, &mut |_| {}),
                Err(DataError::DiskFullWaiting)
            ));
            assert!(matches!(
                plane.merge_segments(),
                Err(DataError::DiskFullWaiting)
            ));
        }
        assert!(recorder.texts.is_empty());
        assert!(checkout.last_failure().is_some());
        space.set(Some(100 + (1 << 30)));
        assert!(fill(&plane, &mut recorder, 100).segments_published > 0);
        assert!(checkout.last_failure().is_none());
    }

    #[test]
    fn disk_full_vector_survey_pauses_the_family_before_the_model_loads() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        project(root.path());
        let checkout = bind(store.path(), root.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        let space = crate::disk_full::free_bytes_for_test(store.path(), Some(100));
        let full = crate::disk_full::fail_write_for_test(store.path(), "vector survey");
        assert!(matches!(plane.fill_waiting(), Err(DataError::DiskFull)));
        drop(full);
        assert!(matches!(checkout.build(), Err(DataError::DiskFullWaiting)));
        space.set(Some(100 + (1 << 30)));
        assert!(plane.fill_waiting().unwrap());
        assert!(
            checkout.last_failure().is_some(),
            "a survey is not a successful write"
        );
        assert!(fill(&plane, &mut Recorder::default(), 100).segments_published > 0);
        assert!(checkout.last_failure().is_none());
    }

    #[test]
    fn disk_full_after_the_timed_wait_a_survey_leaves_the_retry_for_the_fill() {
        let (store, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        project(root.path());
        let checkout = bind(store.path(), root.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        let start = Instant::now();
        checkout.set_disk_retry_time_for_test(start);
        let _space = crate::disk_full::free_bytes_for_test(store.path(), Some(100 << 30));
        let full = crate::disk_full::fail_write_for_test(store.path(), "vector publish");
        let mut recorder = Recorder::default();
        let budget = FillBudget {
            max_batch: 5,
            files_per_round: 100,
        };
        assert!(matches!(
            plane.fill(&mut |texts| recorder.embed(texts), budget, &mut |_| {}),
            Err(DataError::DiskFull)
        ));
        drop(full);
        assert!(matches!(
            plane.fill_waiting(),
            Err(DataError::DiskFullWaiting)
        ));
        checkout.set_disk_retry_time_for_test(start + std::time::Duration::from_secs(30 * 60));
        assert!(plane.fill_waiting().unwrap());
        assert!(
            checkout.last_failure().is_some(),
            "the survey did not publish a vector segment"
        );
        assert!(fill(&plane, &mut recorder, 100).segments_published > 0);
        assert!(checkout.last_failure().is_none());
    }

    /// A round that may not wait, finding another fill of the repository
    /// holding its lock, stops before reading or embedding anything, so its
    /// fill-pool place is free at once; once the lock is free it fills.
    #[test]
    fn a_round_blocked_by_another_fill_stops_before_any_work() {
        let store = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        let checkout = bind(store.path(), dir.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        let other = FillLock::try_take(checkout.family_dir())
            .unwrap()
            .expect("no fill holds the lock yet");
        let mut recorder = Recorder::default();
        let budget = FillBudget {
            max_batch: 5,
            files_per_round: 100,
        };
        let blocked = plane
            .fill_round_unless_blocked(
                &mut |texts, _| recorder.embed(texts),
                budget,
                None,
                &mut |_| {},
            )
            .unwrap();
        assert!(blocked.blocked_by_other_fill, "{blocked:?}");
        assert!(blocked.files_left > 0, "{blocked:?}");
        assert_eq!(blocked.chunks, 0, "a blocked round cut files: {blocked:?}");
        assert!(recorder.texts.is_empty(), "a blocked round embedded texts");

        drop(other);
        let filled = plane
            .fill_round_unless_blocked(
                &mut |texts, _| recorder.embed(texts),
                budget,
                None,
                &mut |_| {},
            )
            .unwrap();
        assert!(!filled.blocked_by_other_fill, "{filled:?}");
        assert!(filled.files_filled > 0, "{filled:?}");
        assert!(!recorder.texts.is_empty());
    }

    #[test]
    fn vectors_discard_members_built_for_a_superseded_generation() {
        let store = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        let checkout = bind(store.path(), dir.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        let view = checkout.view().unwrap();
        let old = plane.load().unwrap();
        let mut latest = None;
        let survey = plane
            .members_with(&view, &old, None, |_, hold_notes| {
                assert!(
                    plane.members.try_lock().is_ok(),
                    "members locked during build"
                );
                assert!(
                    plane.loaded.try_lock().is_ok(),
                    "loaded locked during build"
                );
                let survey = Members::build(&view, &old, 100, None, None, hold_notes)?;
                let mut vectors = VectorSectionsBuilder::new(producer().model).unwrap();
                vectors
                    .add_vector(TextDigest::of(b"new"), &vector_of("new"))
                    .unwrap();
                publish_vectors(&checkout, vectors)?;
                plane.refresh()?;
                latest = Some(plane.snapshot(&view)?);
                Ok(survey)
            })
            .unwrap();
        // The caller still sees its pinned generation, but it cannot replace
        // the survey that a later caller published for the new generation.
        let latest = latest.unwrap();
        assert_eq!(survey.vectors_from, old.generation);
        assert!(latest.loaded.generation > old.generation);
        let cached = plane.cached_snapshot(&view).expect("new survey was lost");
        assert!(Arc::ptr_eq(&cached.members, &latest.members));
    }

    /// A sibling's publication that adds no vectors leaves the plane's
    /// members and fill queue as they are; one that adds vectors is read.
    #[test]
    fn meaning_survey_runs_again_only_when_the_vectors_change() {
        let store = tempfile::tempdir().unwrap();
        let (dir, sibling_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        project(dir.path());
        project(sibling_dir.path());
        let head = bind(store.path(), dir.path());
        let sibling = bind(store.path(), sibling_dir.path());
        let plane = VectorPlane::new(Arc::clone(&head), producer(), 100);
        fill(&plane, &mut Recorder::default(), 100);
        assert!(!plane.fill_waiting().unwrap());
        let answer = |plane: &VectorPlane| {
            let view = head.view().unwrap();
            plane
                .search(&view, &vector_of("pub fn"), 10, &|_| true)
                .unwrap()
                .results
                .iter()
                .map(|result| format!("{result:?}"))
                .collect::<Vec<_>>()
        };
        let before = answer(&plane);
        assert!(!before.is_empty());
        let newest = || head.vector_parts().family.newest_generation().unwrap();
        // Surveys for a fill, member lists built, and chunk maps read.
        let work = |plane: &VectorPlane| {
            head.advance_idle_publication(newest()).unwrap();
            FILL_SURVEYS.with(|count| count.set(0));
            STATUS_MEMBER_BUILDS.with(|count| count.set(0));
            SURVEY_MAP_LOADS.with(|count| count.set(0));
            assert!(!plane.fill_waiting().unwrap());
            plane.snapshot(&head.view().unwrap()).unwrap();
            assert_eq!(plane.loaded.lock().unwrap().generation, newest());
            (
                FILL_SURVEYS.with(std::cell::Cell::get),
                STATUS_MEMBER_BUILDS.with(std::cell::Cell::get),
                SURVEY_MAP_LOADS.with(std::cell::Cell::get),
            )
        };
        for round in 0..2 {
            write(
                sibling_dir.path(),
                "src/sibling.rs",
                &format!("pub fn sibling_{round}() {{}}\n"),
            );
            sibling.record_paths(&[b"src/sibling.rs".to_vec()]).unwrap();
            sibling.refresh_callgraph().unwrap();
            assert!(sibling.publish_changes().unwrap().is_some());
            assert_eq!(work(&plane), (0, 0, 0), "round {round}");
        }
        assert_eq!(answer(&plane), before);

        let mut vectors = VectorSectionsBuilder::new(producer().model).unwrap();
        vectors
            .add_vector(TextDigest::of(b"new"), &vector_of("new"))
            .unwrap();
        publish_vectors(&sibling, vectors).unwrap();
        // Until the plane reads the new vectors, a search reuses its members.
        head.advance_idle_publication(newest()).unwrap();
        STATUS_MEMBER_BUILDS.with(|count| count.set(0));
        plane.snapshot(&head.view().unwrap()).unwrap();
        assert_eq!(STATUS_MEMBER_BUILDS.with(std::cell::Cell::get), 0);
        let (surveys, members, _) = work(&plane);
        assert_eq!((surveys, members), (1, 1), "new vectors must be read");
        assert_eq!(answer(&plane), before);
    }

    /// Opening a segment's vectors reads and checks every scan row, so a
    /// plane does it once for each new vector segment, and never for one
    /// that holds no vectors.
    #[test]
    fn a_new_generation_checks_only_its_new_vectors_and_only_once() {
        use aft_store::vector::scan_checks_for_test;

        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        project(root.path());
        let checkout = bind(store.path(), root.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        fill(&plane, &mut Recorder::default(), 100);
        let refresh_checks = || {
            let before = scan_checks_for_test();
            plane.refresh().unwrap();
            assert_eq!(
                plane.loaded.lock().unwrap().generation,
                checkout.vector_parts().family.newest_generation().unwrap()
            );
            scan_checks_for_test() - before
        };
        for text in ["first", "second"] {
            let mut vectors = VectorSectionsBuilder::new(producer().model).unwrap();
            vectors
                .add_vector(TextDigest::of(text.as_bytes()), &vector_of(text))
                .unwrap();
            publish_vectors(&checkout, vectors).unwrap();
            assert_eq!(refresh_checks(), 1, "{text}");
            assert!(plane.stored_vector(text).unwrap().is_some());
        }
        write(root.path(), "src/added.rs", "pub fn added() {}\n");
        checkout.record_paths(&[b"src/added.rs".to_vec()]).unwrap();
        checkout.refresh_callgraph().unwrap();
        assert!(checkout.publish_changes().unwrap().is_some());
        assert_eq!(refresh_checks(), 0, "a segment without vectors");
    }

    #[test]
    fn vectors_discard_members_built_for_a_superseded_view() {
        let store = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        let checkout = bind(store.path(), dir.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        let view = checkout.view().unwrap();
        let loaded = plane.load().unwrap();
        let mut latest = None;
        plane
            .members_with(&view, &loaded, None, |_, hold_notes| {
                let survey = Members::build(&view, &loaded, 100, None, None, hold_notes)?;
                write(dir.path(), "src/lib.rs", "pub fn edited() {}\n");
                checkout.record_paths(&[b"src/lib.rs".to_vec()])?;
                latest = Some(plane.snapshot(&checkout.view().unwrap())?);
                Ok(survey)
            })
            .unwrap();
        let settled_view = checkout.view().unwrap();
        assert_ne!(settled_view.text_generation(), view.text_generation());
        let latest = latest.unwrap();
        let cached = plane
            .cached_snapshot(&settled_view)
            .expect("new survey was lost");
        assert!(Arc::ptr_eq(&cached.members, &latest.members));
    }

    #[test]
    fn one_round_jobs_reuse_the_queue_until_the_view_or_shared_vectors_change() {
        let store = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        let checkout = bind(store.path(), dir.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        let round = || {
            plane
                .fill_rounds(
                    &mut |texts| Ok(texts.iter().map(|text| vector_of(text)).collect()),
                    FillBudget {
                        max_batch: 5,
                        files_per_round: 1,
                    },
                    1,
                    &mut |_| {},
                )
                .unwrap()
        };
        FILL_SURVEYS.with(|surveys| surveys.set(0));
        let first = round();
        let second = round();
        assert_eq!(first.files_filled, 1);
        assert_eq!(second.files_filled, 1);
        assert_eq!(second.files_queued + 1, first.files_queued);
        assert_eq!(FILL_SURVEYS.with(std::cell::Cell::get), 1);

        write(dir.path(), "src/lib.rs", "pub fn edited() {}\n");
        checkout.record_paths(&[b"src/lib.rs".to_vec()]).unwrap();
        round();
        assert_eq!(FILL_SURVEYS.with(std::cell::Cell::get), 2);

        let mut external = VectorSectionsBuilder::new(producer().model).unwrap();
        external
            .add_vector(TextDigest::of(b"external"), &vector_of("external"))
            .unwrap();
        publish_vectors(&checkout, external).unwrap();
        round();
        assert_eq!(FILL_SURVEYS.with(std::cell::Cell::get), 3);
    }

    #[test]
    fn cancelled_fill_neither_dispatches_another_batch_nor_publishes() {
        let store = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        let checkout = bind(store.path(), dir.path());
        let family = checkout.vector_parts().family;
        let initial = family.newest_generation().unwrap();
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        for max_batch in [1, usize::MAX] {
            let token = crate::executor::JobCancellation::new();
            let _context = crate::executor::install_job_cancellation(token.clone());
            let mut calls = 0;
            let result = plane.fill_rounds(
                &mut |texts| {
                    calls += 1;
                    token.request_cancel();
                    Ok(texts.iter().map(|text| vector_of(text)).collect())
                },
                FillBudget {
                    max_batch,
                    files_per_round: 100,
                },
                1,
                &mut |_| {},
            );
            assert!(matches!(result, Err(DataError::Cancelled)));
            assert_eq!(calls, 1);
            assert_eq!(family.newest_generation().unwrap(), initial);
        }
    }

    /// A small project in four languages, with exported and private
    /// symbols, tests, and copies of one function so equal texts and
    /// vectors occur.
    fn project(root: &Path) {
        write(root, "Cargo.toml", "[package]\nname = \"demo\"\n");
        write(
            root,
            "src/lib.rs",
            "//! A demo library.\nmod util;\n\n/// Opens the store.\npub fn open_store(path: &str) -> usize {\n    let size = path.len();\n    size * 2\n}\n\nfn private_helper(x: u32) -> u32 {\n    x + 1\n}\n\npub struct Config {\n    pub name: String,\n    pub size: usize,\n}\n\nimpl Config {\n    pub fn new(name: &str) -> Self {\n        Self { name: name.to_string(), size: 0 }\n    }\n\n    fn grow(&mut self) {\n        self.size += 1;\n    }\n}\n",
        );
        write(
            root,
            "src/util.rs",
            "pub fn callee() {\n    println!(\"called\");\n}\n\npub fn twin() {\n    println!(\"twin\");\n}\n\npub fn twin_again() {\n    println!(\"twin\");\n}\n",
        );
        write(
            root,
            "web/app.ts",
            "import { load } from './config';\n\nexport class App {\n  run(): number {\n    return load().start();\n  }\n}\n\nexport const make = () => {\n  return new App();\n};\n\nfunction hidden(a: number) {\n  return a * 2;\n}\n",
        );
        write(
            root,
            "tool/main.py",
            "import os\n\nclass Tool:\n    def run(self):\n        return os.getcwd()\n\n    def stop(self):\n        return None\n\ndef helper(value):\n    return value + 1\n",
        );
        write(
            root,
            "deploy/app.yaml",
            "apiVersion: v1\nkind: Service\nmetadata:\n  name: demo\nspec:\n  ports:\n    - port: 80\n",
        );
        write(
            root,
            "tests/store_test.rs",
            "#[test]\nfn opens_the_store() {\n    assert_eq!(demo::open_store(\"ab\"), 4);\n}\n",
        );
        write(root, "README.md", "# Demo\n\nNothing to embed here.\n");
    }

    /// A fill dates its progress by what it stores: each round that stores
    /// moves the meaning plane's last-store time and keeps the fill's start,
    /// and what stores nothing (a wait, or a round with nothing left to
    /// fill) leaves it where it was.
    #[test]
    fn each_store_moves_the_fills_progress_time_and_nothing_else_does() {
        use crate::data_layer::meaning::{Meaning, Round};
        let store = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        let checkout = bind(store.path(), dir.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        let meaning = Meaning::default();
        let mut recorder = Recorder::default();
        let mut round = || {
            meaning.note_round_started();
            plane
                .fill_rounds(
                    &mut |texts| recorder.embed(texts),
                    FillBudget {
                        max_batch: 5,
                        files_per_round: 1,
                    },
                    1,
                    &mut |step| meaning.note_progress(step),
                )
                .unwrap()
        };

        assert_eq!(round().segments_published, 1);
        let first = meaning.times();
        let started = first.started_at_ms.expect("the fill started");
        let stored = first.stored_at_ms.expect("the round stored");
        assert!(stored >= started);

        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(round().segments_published, 1);
        let second = meaning.times();
        assert_eq!(second.started_at_ms, Some(started), "one fill, one start");
        assert!(second.stored_at_ms.unwrap() > stored, "a store moves it");

        // A wait for another fill stores nothing.
        meaning.note_progress(FillProgress {
            waiting: true,
            ..FillProgress::default()
        });
        assert_eq!(meaning.times(), second);

        // Fill the rest; once nothing is left, a round stores nothing and
        // the time stays where the last store left it.
        while round().files_left > 0 {}
        let filled = meaning.times();
        std::thread::sleep(Duration::from_millis(5));
        let idle = round();
        assert_eq!((idle.files_queued, idle.segments_published), (0, 0));
        assert_eq!(meaning.times(), filled);

        // A round that finishes the fill ends it; the last store stays.
        meaning.note_round_ended(&Round::Done);
        assert_eq!(
            meaning.times(),
            crate::data_layer::meaning::FillTimes {
                started_at_ms: None,
                stored_at_ms: filled.stored_at_ms,
            }
        );
    }

    /// The plane's memory is what it loaded and built: an unfilled plane
    /// holds its model's identity alone; a filled and searched one also
    /// holds the members of the view it searched, at least one entry per file.
    /// The index of every vector's text is the process's, at least one entry
    /// per vector.
    #[test]
    fn the_plane_measures_what_it_loaded_and_built() {
        use aft_store::heap::{heap_bytes_of, Seen};
        let store = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        project(dir.path());
        let checkout = bind(store.path(), dir.path());
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        let identity = heap_bytes_of(&plane.producer.model);
        let empty = plane.memory(&mut Seen::new());
        assert!(empty >= identity);

        fill(&plane, &mut Recorder::default(), 100);
        let view = checkout.view().unwrap();
        let snapshot = plane.snapshot(&view).unwrap();
        assert!(snapshot.chunks() > 0);
        let loaded = heap_bytes_of(&*plane.loaded.lock().unwrap());
        let members = heap_bytes_of(&*plane.members.lock().unwrap());
        let vectors = snapshot.loaded.shared.as_ref().unwrap().vectors();
        let stored = snapshot.loaded.vectors.bytes();
        assert!(
            stored >= vectors * std::mem::size_of::<(TextDigest, aft_store::vector::UnitRef)>(),
            "{stored} bytes for {vectors} vectors"
        );
        let files = snapshot.members.files.len();
        assert!(
            members >= files * std::mem::size_of::<SearchFile>(),
            "{members} bytes for {files} files"
        );
        assert_eq!(plane.memory(&mut Seen::new()), identity + loaded + members);
    }

    fn bind(store: &Path, root: &Path) -> Arc<Checkout> {
        let checkout =
            Checkout::bind(Arc::new(DataLayer::new(8 << 20, 2)), store, family(), root).unwrap();
        checkout.build().unwrap();
        Arc::new(checkout)
    }

    /// The fields of a result row, with the score's bits.
    fn row(result: &SemanticResult) -> String {
        format!(
            "{} {} {:?} {:?} {}-{} {} {:08x} {:08x} {} {} {:?}",
            result.file.display(),
            result.name,
            result.qualified_name,
            result.kind,
            result.start_line,
            result.end_line,
            result.exported,
            result.score.to_bits(),
            result.rank_score.to_bits(),
            result.cap_protected,
            result.source,
            result.snippet,
        )
    }

    fn rows(results: &[SemanticResult]) -> Vec<String> {
        results.iter().map(row).collect()
    }

    fn queries() -> Vec<Vec<f32>> {
        let mut queries: Vec<Vec<f32>> = (0..12u8)
            .map(|seed| {
                let hash = blake3::hash(&[seed]);
                (0..DIMENSIONS)
                    .map(|i| (f32::from(hash.as_bytes()[i]) - 127.5) / 40.0)
                    .collect()
            })
            .collect();
        // The shared vector itself: every chunk holding it ties for first.
        queries.push(vector_of_tie());
        // A zero query scores every chunk 0.0: the whole order is ties.
        queries.push(vec![0.0; DIMENSIONS]);
        queries
    }

    fn vector_of_tie() -> Vec<f32> {
        (0..DIMENSIONS).map(|i| 0.25 + i as f32 / 32.0).collect()
    }

    #[test]
    fn a_view_search_returns_what_todays_index_returns_over_the_same_vectors() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let store = tempfile::tempdir().unwrap();
        project(&root);
        let checkout = bind(store.path(), &root);
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 20_000);
        let mut recorder = Recorder::default();
        let report = fill(&plane, &mut recorder, 2);
        assert_eq!(report.error, None);
        assert!(report.segments_published >= 3, "{report:?}");
        let view = checkout.view().unwrap();
        let coverage = plane.coverage(&view).unwrap();
        assert!(coverage.complete(), "{coverage:?}");
        assert_eq!(coverage.files, 7, "{coverage:?}");
        assert_eq!(coverage.files_embedded, 7);
        assert_eq!(coverage.chunks, coverage.chunks_embedded);

        // Today's index, built from the same files in the same order with
        // the same embedder.
        let files: Vec<PathBuf> = view
            .current_state()
            .paths()
            .iter()
            .filter(|record| is_semantic_path(&record.path))
            .map(|record| root.join(native_path(&record.path).unwrap()))
            .collect();
        let mut today_embedder = Recorder::default();
        let today =
            SemanticIndex::build(&root, &files, &mut |texts| today_embedder.embed(texts), 5)
                .unwrap();
        assert_eq!(today.len(), coverage.chunks_embedded);
        // Both embedded the same texts, so equal vectors.
        let embedded: BTreeSet<&String> = recorder.texts.iter().collect();
        let today_texts: BTreeSet<&String> = today_embedder.texts.iter().collect();
        assert_eq!(embedded, today_texts);
        let tied = recorder
            .texts
            .iter()
            .filter(|text| vector_of(text) == vector_of_tie())
            .count();
        assert!(tied >= 3, "the fixture must produce equal scores: {tied}");

        let tests_dir = root.join("tests");
        let src_dir = root.join("src");
        let filters: [(&str, Box<dyn Fn(&Path) -> bool>); 4] = [
            ("everything", Box::new(|_| true)),
            (
                "no tests",
                Box::new(move |file| !file.starts_with(&tests_dir)),
            ),
            ("src only", Box::new(move |file| file.starts_with(&src_dir))),
            ("nothing", Box::new(|_| false)),
        ];
        let mut compared = 0;
        for (label, include) in &filters {
            for query in queries() {
                for k in [1, 3, 8, 1000] {
                    let expected = today.search_filtered(&query, k, |file| include(file));
                    let found = plane.search(&view, &query, k, &**include).unwrap();
                    assert_eq!(
                        rows(&found.results),
                        rows(&expected),
                        "{label}, k {k}, query {query:?}"
                    );
                    compared += expected.len();
                }
            }
        }
        assert!(compared > 500, "{compared} rows compared");

        // As today, queries the model cannot score find nothing.
        let mut bad = vector_of_tie();
        bad[3] = f32::NAN;
        for query in [bad, vec![1.0; DIMENSIONS + 1]] {
            assert!(today.search(&query, 5).is_empty());
            assert!(plane
                .search(&view, &query, 5, &|_| true)
                .unwrap()
                .results
                .is_empty());
        }
        assert!(plane
            .search(&view, &vector_of_tie(), 0, &|_| true)
            .unwrap()
            .results
            .is_empty());

        // A plane bound afresh reads the published vectors without
        // embedding anything, and answers the same.
        let again = VectorPlane::new(Arc::clone(&checkout), producer(), 20_000);
        let mut idle = Recorder::default();
        let report = fill(&again, &mut idle, 2);
        assert!(idle.texts.is_empty(), "{report:?}");
        assert_eq!(report.files_already_embedded, 7);
        for query in queries() {
            assert_eq!(
                rows(&again.search(&view, &query, 10, &|_| true).unwrap().results),
                rows(&today.search(&query, 10)),
            );
        }
    }

    #[test]
    fn memory_figure_vector_read_caches_advance_the_checkout_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();
        project(&root);
        let checkout = bind(store.path(), &root);
        let filled = VectorPlane::new(Arc::clone(&checkout), producer(), 20_000);
        let mut recorder = Recorder::default();
        assert_eq!(fill(&filled, &mut recorder, 2).error, None);
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 20_000);
        let view = checkout.view().unwrap();
        let epoch = checkout.memory_epoch();
        plane.coverage(&view).unwrap();
        assert!(
            checkout.memory_epoch() > epoch,
            "generation and member caches were loaded"
        );
        let epoch = checkout.memory_epoch();
        plane.coverage(&view).unwrap();
        assert_eq!(
            checkout.memory_epoch(),
            epoch,
            "an unchanged cache stays unchanged"
        );
        let include = |path: &Path| path.starts_with(root.join("src"));
        assert!(!plane
            .search(&view, &vector_of_tie(), 5, &include)
            .unwrap()
            .results
            .is_empty());
        assert!(
            checkout.memory_epoch() > epoch,
            "filtered search cached a subset"
        );
        let epoch = checkout.memory_epoch();
        plane.search(&view, &vector_of_tie(), 5, &include).unwrap();
        assert_eq!(checkout.memory_epoch(), epoch);
    }

    #[test]
    fn single_file_scores_preserve_the_warm_filtered_meaning_subset() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();
        project(&root);
        let checkout = bind(store.path(), &root);
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 20_000);
        assert_eq!(fill(&plane, &mut Recorder::default(), 2).error, None);
        let view = checkout.view().unwrap();
        let meaning = plane.snapshot(&view).unwrap();
        let query = vector_of_tie();
        let paths = [
            root.join("src/lib.rs"),
            root.join("src/util.rs"),
            root.join("missing.rs"),
        ];
        let expected: Vec<_> = paths
            .iter()
            .map(|path| {
                meaning
                    .search(&query, 1, &|file| file == path)
                    .unwrap()
                    .first()
                    .map(|hit| hit.score.to_bits())
            })
            .collect();
        assert!(expected[0].is_some() && expected[1].is_some() && expected[2].is_none());
        let include = |path: &Path| path.starts_with(root.join("src"));
        let warm = meaning.search(&query, 5, &include).unwrap();
        let epoch = checkout.memory_epoch();
        let actual: Vec<_> = paths
            .iter()
            .map(|path| {
                meaning
                    .best_file_score(&query, path)
                    .unwrap()
                    .map(f32::to_bits)
            })
            .collect();
        assert_eq!(actual, expected);
        assert_eq!(
            rows(&meaning.search(&query, 5, &include).unwrap()),
            rows(&warm)
        );
        assert_eq!(
            checkout.memory_epoch(),
            epoch,
            "file lookups rebuilt the filtered subset"
        );
    }

    /// Every chunk text of the semantic files under `root`, as a fill cuts
    /// them.
    fn texts_under(root: &Path, state: &CheckoutState) -> BTreeSet<String> {
        let mut texts = BTreeSet::new();
        for record in state.paths() {
            if !is_semantic_path(&record.path) || !record.kind.has_content() {
                continue;
            }
            let bytes = std::fs::read(root.join(native_path(&record.path).unwrap())).unwrap();
            if let Cut::Chunks(chunks) =
                cut_file(root, &record.path, &bytes, EmbedTextCaps::default())
            {
                texts.extend(chunks.into_iter().map(|chunk| chunk.text));
            }
        }
        texts
    }

    /// Copies the files of `from` into `to`.
    fn copy_tree(from: &Path, to: &Path) {
        for entry in walkdir_files(from) {
            let relative = entry.strip_prefix(from).unwrap();
            let target = to.join(relative);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::copy(&entry, target).unwrap();
        }
    }

    fn walkdir_files(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(walkdir_files(&path));
            } else {
                files.push(path);
            }
        }
        files
    }

    #[test]
    fn a_second_checkout_embeds_only_what_no_checkout_embedded() {
        let store = tempfile::tempdir().unwrap();
        let first_root = tempfile::tempdir().unwrap();
        let first_root = std::fs::canonicalize(first_root.path()).unwrap();
        project(&first_root);
        let first = bind(store.path(), &first_root);
        let first_plane = VectorPlane::new(Arc::clone(&first), producer(), 20_000);
        let mut recorder = Recorder::default();
        fill(&first_plane, &mut recorder, 3);
        let first_texts = texts_under(&first_root, first.view().unwrap().current_state());
        let embedded: BTreeSet<String> = recorder.texts.iter().cloned().collect();
        assert_eq!(embedded, first_texts);
        assert_eq!(recorder.texts.len(), first_texts.len(), "each text once");

        // The same project at another commit: one function's body edited,
        // a file added and a file deleted.
        let second_root = tempfile::tempdir().unwrap();
        let second_root = std::fs::canonicalize(second_root.path()).unwrap();
        copy_tree(&first_root, &second_root);
        let lib = std::fs::read_to_string(second_root.join("src/lib.rs")).unwrap();
        write(&second_root, "src/lib.rs", &lib.replace("x + 1", "x + 2"));
        write(
            &second_root,
            "src/extra.rs",
            "pub fn extra_work(items: &[u8]) -> usize {\n    items.len()\n}\n",
        );
        std::fs::remove_file(second_root.join("tool/main.py")).unwrap();
        let second = bind(store.path(), &second_root);
        let second_plane = VectorPlane::new(Arc::clone(&second), producer(), 20_000);
        let mut recorder = Recorder::default();
        let report = fill(&second_plane, &mut recorder, 3);
        let second_texts = texts_under(&second_root, second.view().unwrap().current_state());
        let expected: BTreeSet<String> = second_texts.difference(&first_texts).cloned().collect();
        let embedded: BTreeSet<String> = recorder.texts.iter().cloned().collect();
        assert_eq!(embedded, expected, "{report:?}");
        // Only the edited function's chunk and the new file's: the edited
        // file's other chunks are shared.
        assert!(!expected.is_empty() && expected.len() <= 4, "{expected:?}");
        assert_eq!(report.files_queued, 2, "{report:?}");
        assert!(report.chunks_reused > 0, "{report:?}");
        assert!(second_plane
            .coverage(&second.view().unwrap())
            .unwrap()
            .complete());

        // Building either checkout again keeps the vectors the other reads:
        // neither fill embeds anything.
        first.build().unwrap();
        second.build().unwrap();
        for (plane, checkout) in [(&first_plane, &first), (&second_plane, &second)] {
            let mut idle = Recorder::default();
            fill(plane, &mut idle, 3);
            assert!(idle.texts.is_empty(), "{:?}", idle.texts);
            let view = checkout.view().unwrap();
            assert!(plane.coverage(&view).unwrap().complete());
            assert!(!plane
                .search(&view, &vector_of_tie(), 3, &|_| true)
                .unwrap()
                .results
                .is_empty());
        }
    }

    /// The family's segments that hold vectors.
    fn vector_segment_count(checkout: &Checkout) -> usize {
        let parts = checkout.vector_parts();
        let snapshot = parts.family.snapshot().unwrap();
        snapshot
            .manifest()
            .segments()
            .iter()
            .filter(|entry| {
                let segment = snapshot
                    .open_segment(entry.id, &parts.known, Arc::new(BlockCache::new(1 << 20)))
                    .unwrap();
                VectorSegment::open(&segment).unwrap().is_some()
            })
            .count()
    }

    /// A file of its own for the merge tests, one function each.
    fn extra_file(root: &Path, index: usize, body: &str) {
        write(
            root,
            &format!("src/extra{index}.rs"),
            &format!("pub fn extra_{index}(value: u8) -> u8 {{\n    {body}\n}}\n"),
        );
    }

    /// What `plane` answers for `view` to every test query.
    fn answers(plane: &VectorPlane, checkout: &Checkout) -> Vec<Vec<String>> {
        let view = checkout.view().unwrap();
        queries()
            .iter()
            .map(|query| rows(&plane.search(&view, query, 10, &|_| true).unwrap().results))
            .collect()
    }

    fn pick(victims: &[(u64, usize)], budget: usize, pressure: bool) -> Vec<usize> {
        let mut candidates: Vec<MergeCandidate> = victims
            .iter()
            .enumerate()
            .map(|(place, &(size, copy_bytes))| MergeCandidate {
                place,
                size,
                copy_bytes,
            })
            .collect();
        choose_merge(&mut candidates, budget, pressure)
    }

    #[test]
    fn merge_tiers_allow_a_larger_victim_only_after_the_small_ones_add_up() {
        assert_eq!(pick(&[(2, 2), (4, 4), (25, 25)], 32, false), [0, 1]);
        assert_eq!(pick(&[(2, 2), (4, 4), (24, 24)], 32, false), [0, 1, 2]);
        assert_eq!(pick(&[(2, 2), (20, 13), (25, 1)], 14, false), [1, 2]);
        assert_eq!(pick(&[(2, 2), (3, 3), (4, 1)], 4, false), [0, 2]);
    }

    #[test]
    fn merge_pressure_relaxes_size_but_not_the_live_vector_budget() {
        let victims = [(2, 2), (12, 4), (80, 1)];
        assert!(pick(&victims, 5, false).is_empty());
        assert!(pick(&victims, 2, true).is_empty());
        assert_eq!(pick(&victims, 5, true), [2, 0]);
    }

    #[test]
    fn a_fill_compacts_small_edits_without_rewriting_the_base_segment() {
        const BASE_FILES: usize = 512;
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        for i in 0..BASE_FILES {
            extra_file(&root, i, &format!("value + {}", i % 97));
        }
        let checkout = bind(store.path(), &root);
        let mut plane = VectorPlane::new(Arc::clone(&checkout), producer(), BASE_FILES + MERGE_AT)
            .with_merge_grace(Duration::ZERO);
        plane.merge.merge_at = usize::MAX;
        let mut recorder = Recorder::default();
        assert_eq!(
            fill(&plane, &mut recorder, BASE_FILES).segments_published,
            1
        );
        let initial = plane.load().unwrap();
        let base_segment = *initial.open.keys().next().unwrap();
        drop(initial);

        let mut paths = Vec::new();
        for i in BASE_FILES..BASE_FILES + MERGE_AT {
            extra_file(&root, i, &format!("value + {}", i % 97));
            paths.push(format!("src/extra{i}.rs").into_bytes());
        }
        checkout.record_paths(&paths).unwrap();
        checkout.refresh_callgraph().unwrap();
        assert_eq!(fill(&plane, &mut recorder, 1).segments_published, MERGE_AT);
        let loaded = plane.load().unwrap();
        let manifest = loaded._snapshot.as_ref().unwrap().manifest();
        let segment_bytes = |id| manifest.segment(id).unwrap().len;
        let edits_bytes: u64 = loaded
            .open
            .keys()
            .copied()
            .filter(|&id| id != base_segment)
            .map(segment_bytes)
            .sum();
        assert!(segment_bytes(base_segment) > MERGE_SIZE_RATIO * edits_bytes);
        drop(loaded);
        let before = answers(&plane, &checkout);
        assert!(before.iter().any(|rows| !rows.is_empty()));

        plane.merge.merge_at = MERGE_AT;
        let report = fill(&plane, &mut recorder, 1);
        assert_eq!(report.merges, 1, "{report:?}");
        assert_eq!(report.merged_segments, MERGE_AT, "{report:?}");
        let loaded = plane.load().unwrap();
        assert_eq!(loaded.open.len(), 2);
        assert!(loaded.open.contains_key(&base_segment));
        assert_eq!(answers(&plane, &checkout), before);
    }

    #[test]
    fn fill_compaction_skips_the_writer_for_a_current_tier_rejection() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let checkout = bind(store.path(), root.path());
        let mut plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        plane.merge.merge_at = 2;
        let publish = |count: usize| {
            let mut segment = VectorSectionsBuilder::new(producer().model).unwrap();
            for i in 0..count {
                segment
                    .add_vector(TextDigest::of(&i.to_le_bytes()), &vector_of("stored"))
                    .unwrap();
            }
            publish_vectors(&checkout, segment).unwrap();
        };
        publish(1);
        publish(300);
        let last_old = plane
            .load()
            .unwrap()
            .open
            .values()
            .map(|segment| segment.created_unix_ms())
            .max()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while unix_ms() <= last_old {
            assert!(Instant::now() < deadline, "segment clock did not advance");
            std::thread::sleep(Duration::from_millis(1));
        }
        publish(1);
        let mut loaded = plane.load().unwrap();
        assert_eq!(loaded.open.len(), 3);
        let mut report = FillReport::default();
        MERGE_NOW_MS.with(|clock| clock.set(Some(last_old + plane.merge.grace_ms())));
        assert!(plane.merge_ready(&loaded));
        // The authoritative check also declines: only the two differently
        // sized segments are old enough, so there is no fan-out fallback.
        assert!(plane.merge_segments().unwrap().is_none());
        MERGE_WRITER_ATTEMPTS.with(|attempts| attempts.set(0));
        checkout
            .disk_write_attempt(WriteClass::Large, |attempt| {
                plane.maybe_merge(attempt, &mut loaded, None, &mut report)
            })
            .unwrap();
        assert_eq!(MERGE_WRITER_ATTEMPTS.with(std::cell::Cell::get), 0);
        assert_eq!(report.merges, 0);

        // The same old descriptors are not allowed to veto a writer once
        // the family has published again, even if the latest check declines.
        publish(1);
        checkout
            .disk_write_attempt(WriteClass::Large, |attempt| {
                plane.maybe_merge(attempt, &mut loaded, None, &mut report)
            })
            .unwrap();
        MERGE_NOW_MS.with(|clock| clock.set(None));
        assert_eq!(MERGE_WRITER_ATTEMPTS.with(std::cell::Cell::get), 1);
        assert_eq!(report.merges, 0);
    }

    #[test]
    fn a_fill_round_waits_for_the_second_eligible_vector_segment() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        extra_file(root.path(), 0, "value + 1");
        extra_file(root.path(), 1, "value + 2");
        let checkout = bind(store.path(), root.path());
        let mut plane = VectorPlane::new(Arc::clone(&checkout), producer(), 100);
        plane.merge.merge_at = 1;
        let grace = plane.merge.grace_ms();
        let round = || {
            plane
                .fill_rounds(
                    &mut |texts| Recorder::default().embed(texts),
                    FillBudget {
                        max_batch: 5,
                        files_per_round: 1,
                    },
                    1,
                    &mut |_| {},
                )
                .unwrap()
        };
        assert_eq!(round().segments_published, 1);
        let first = plane.load().unwrap();
        assert_eq!(first.open.len(), 1);
        let first_created = first.open.values().next().unwrap().created_unix_ms();
        drop(first);

        // Write the second segment on a different millisecond. Only the
        // eligibility clock advances by the grace period, not the disk clock.
        let deadline = Instant::now() + Duration::from_secs(30);
        while unix_ms() <= first_created {
            assert!(Instant::now() < deadline, "segment clock did not advance");
            std::thread::sleep(Duration::from_millis(1));
        }
        let now = first_created + grace;
        MERGE_NOW_MS.with(|clock| clock.set(Some(now)));
        MERGE_WRITER_ATTEMPTS.with(|attempts| attempts.set(0));
        let young = round();
        assert_eq!(young.segments_published, 1);
        assert_eq!(young.merges, 0);
        assert_eq!(MERGE_WRITER_ATTEMPTS.with(std::cell::Cell::get), 0);
        let loaded = plane.load().unwrap();
        assert_eq!(loaded.open.len(), 2);
        assert_eq!(
            loaded
                .open
                .values()
                .filter(|segment| now.saturating_sub(segment.created_unix_ms()) >= grace)
                .count(),
            1,
        );
        let due = loaded
            .open
            .values()
            .map(|segment| segment.created_unix_ms())
            .max()
            .unwrap()
            + grace;
        drop(loaded);

        // The next fill sees that the second segment is old enough even
        // though no other writer has published a new manifest.
        MERGE_NOW_MS.with(|clock| clock.set(Some(due)));
        let aged = round();
        MERGE_NOW_MS.with(|clock| clock.set(None));
        assert_eq!(MERGE_WRITER_ATTEMPTS.with(std::cell::Cell::get), 1);
        assert_eq!(aged.segments_published, 0);
        assert_eq!(aged.merges, 1);
        assert_eq!(aged.merged_segments, 2);
        assert_eq!(vector_segment_count(&checkout), 1);
        assert!(plane
            .coverage(&checkout.view().unwrap())
            .unwrap()
            .complete());
    }

    #[test]
    fn compaction_copies_old_vectors_reused_by_a_young_map_from_another_process() {
        let store = tempfile::tempdir().unwrap();
        let editing_root = tempfile::tempdir().unwrap();
        let merging_root = tempfile::tempdir().unwrap();
        let path = b"src/lib.rs";
        let edited = "pub fn changed_in_other_process(value: i32) -> i32 { value + 7 }\n";
        write(editing_root.path(), "src/lib.rs", "pub fn original() {}\n");
        write(merging_root.path(), "src/lib.rs", "pub fn sibling() {}\n");
        // Each bind creates a separate DataLayer, so the merging checkout
        // sees only the editing checkout's published state.
        let editing = bind(store.path(), editing_root.path());
        let merging = bind(store.path(), merging_root.path());
        let editing_plane = VectorPlane::new(Arc::clone(&editing), producer(), 100);
        let mut merging_plane = VectorPlane::new(Arc::clone(&merging), producer(), 100);
        merging_plane.merge.merge_at = 2;

        // Store the reusable vectors with no map, so published states alone
        // cannot cause the merge to copy them.
        let Cut::Chunks(chunks) =
            cut_file(editing.root(), path, edited.as_bytes(), producer().caps)
        else {
            panic!("the edited file must produce chunks");
        };
        let reusable = chunks
            .into_iter()
            .map(|chunk| chunk.text)
            .collect::<HashSet<_>>();
        assert!(!reusable.is_empty());
        let mut old = VectorSectionsBuilder::new(producer().model).unwrap();
        for text in &reusable {
            old.add_vector(TextDigest::of(text.as_bytes()), &vector_of(text))
                .unwrap();
        }
        publish_vectors(&editing, old).unwrap();
        let mut old = VectorSectionsBuilder::new(producer().model).unwrap();
        old.add_vector(TextDigest::of(b"unreferenced"), &vector_of("unreferenced"))
            .unwrap();
        publish_vectors(&editing, old).unwrap();
        let old = editing_plane.load().unwrap();
        let latest_old = old
            .open
            .values()
            .map(|segment| segment.created_unix_ms())
            .max()
            .unwrap();
        let old_ids = old.open.keys().copied().collect::<Vec<_>>();
        assert_eq!(old_ids.len(), 2);
        drop(old);

        let deadline = Instant::now() + Duration::from_secs(30);
        while unix_ms() <= latest_old {
            assert!(Instant::now() < deadline, "segment clock did not advance");
            std::thread::sleep(Duration::from_millis(1));
        }
        write(editing_root.path(), "src/lib.rs", edited);
        editing.record_paths(&[path.to_vec()]).unwrap();
        let view = editing.view().unwrap();
        assert_ne!(
            view.state().get(path).unwrap().content,
            view.current_state().get(path).unwrap().content
        );
        let mut embedder = Recorder::default();
        assert_eq!(fill(&editing_plane, &mut embedder, 1).files_filled, 1);
        assert!(
            embedder.texts.is_empty(),
            "the young map must reuse the old vectors"
        );
        assert!(editing_plane.coverage(&view).unwrap().complete());
        let loaded = editing_plane.load().unwrap();
        let young = *loaded.open.keys().find(|id| !old_ids.contains(id)).unwrap();
        assert!(loaded.open[&young].created_unix_ms() > latest_old);
        drop(loaded);

        MERGE_NOW_MS.with(|clock| clock.set(Some(latest_old + merging_plane.merge.grace_ms())));
        let merged = merging_plane.merge_segments();
        MERGE_NOW_MS.with(|clock| clock.set(None));
        let merged = merged.unwrap().unwrap();
        assert_eq!(merged.merged, 2);
        assert_eq!(merged.vectors, reusable.len());
        let loaded = editing_plane.load().unwrap();
        assert!(
            loaded.open.contains_key(&young),
            "the young map was not merged"
        );
        assert!(old_ids.iter().all(|old| !loaded.open.contains_key(old)));
        assert!(editing_plane.coverage(&view).unwrap().complete());
        for text in reusable {
            assert_eq!(
                editing_plane.stored_vector(&text).unwrap(),
                Some(vector_of(&text))
            );
        }
    }

    /// Merging vector segments keeps exactly what a reader reaches in them:
    /// another checkout's vectors, those only its edit not yet published
    /// reads included, and the merging checkout's alike, so both search and
    /// cover as before; the chunk map and vector of a file content no
    /// checkout holds any more leave with the merged segments. Segments
    /// younger than the grace are not merged.
    #[test]
    fn merged_vector_segments_keep_what_every_checkout_reaches() {
        let store = tempfile::tempdir().unwrap();
        let first_root = tempfile::tempdir().unwrap();
        let first_root = std::fs::canonicalize(first_root.path()).unwrap();
        project(&first_root);
        for index in 0..2 * MERGE_AT {
            extra_file(&first_root, index, &format!("value + {index}"));
        }
        // Both checkouts bound in one process, as a running AFT binds them.
        let layer = Arc::new(DataLayer::new(8 << 20, 2));
        let bind_here = |root: &Path| {
            let checkout =
                Checkout::bind(Arc::clone(&layer), store.path(), family(), root).unwrap();
            checkout.build().unwrap();
            Arc::new(checkout)
        };
        let first = bind_here(&first_root);
        let first_plane = VectorPlane::new(Arc::clone(&first), producer(), 20_000);
        // Two files a round, so the segment holding the first extra file's
        // vectors holds another file's too, and stays after the first one
        // changes.
        MERGE_WRITER_ATTEMPTS.with(|attempts| attempts.set(0));
        let report = fill(&first_plane, &mut Recorder::default(), 2);
        assert!(report.segments_published > MERGE_AT, "{report:?}");
        assert_eq!(report.merges, 0, "every segment is younger than the grace");
        assert_eq!(MERGE_WRITER_ATTEMPTS.with(std::cell::Cell::get), 0);

        // A second checkout: one function edited, a file added, and the
        // first extra file gone.
        let second_root = tempfile::tempdir().unwrap();
        let second_root = std::fs::canonicalize(second_root.path()).unwrap();
        copy_tree(&first_root, &second_root);
        let lib = std::fs::read_to_string(second_root.join("src/lib.rs")).unwrap();
        write(&second_root, "src/lib.rs", &lib.replace("x + 1", "x + 2"));
        write(
            &second_root,
            "src/second.rs",
            "pub fn second_only(items: &[u8]) -> usize {\n    items.len()\n}\n",
        );
        std::fs::remove_file(second_root.join("src/extra0.rs")).unwrap();
        let second = bind_here(&second_root);
        let second_plane = VectorPlane::new(Arc::clone(&second), producer(), 20_000);
        fill(&second_plane, &mut Recorder::default(), 1);

        // The first checkout's first extra file changes and is published:
        // no checkout holds its old content any more.
        extra_file(&first_root, 0, "value * 7");
        first.record_paths(&[b"src/extra0.rs".to_vec()]).unwrap();
        first.refresh_callgraph().unwrap();
        first.publish_changes().unwrap().expect("published");
        fill(&first_plane, &mut Recorder::default(), 1);

        // The second checkout then edits its own file and does not publish
        // the edit: what its fill embeds for it only its unpublished state
        // reads.
        write(
            &second_root,
            "src/second.rs",
            "pub fn second_only(items: &[u8]) -> usize {\n    items.len() * 3\n}\n",
        );
        second.record_paths(&[b"src/second.rs".to_vec()]).unwrap();
        second.refresh_callgraph().unwrap();
        let unpublished = fill(&second_plane, &mut Recorder::default(), 1);
        assert!(unpublished.chunks_embedded >= 1, "{unpublished:?}");

        let first_before = answers(&first_plane, &first);
        let second_before = answers(&second_plane, &second);
        assert!(first_before.iter().any(|rows| !rows.is_empty()));
        for (plane, checkout) in [(&first_plane, &first), (&second_plane, &second)] {
            let coverage = plane.coverage(&checkout.view().unwrap()).unwrap();
            assert!(coverage.complete(), "before the merge: {coverage:?}");
        }
        let segments_before = vector_segment_count(&first);
        let bound = first.bound_states();
        let limits = MergeLimits {
            grace: Duration::ZERO,
            ..MergeLimits::default()
        };
        let merged = first
            .disk_write_attempt(WriteClass::Large, |attempt| {
                merge_vector_segments(
                    attempt,
                    &first.vector_parts(),
                    producer().model(),
                    &bound,
                    limits,
                    None,
                    &mut MergeCheck::new(first.family_dir()),
                )
            })
            .unwrap()
            .expect("merged");
        assert!(merged.merged >= 2, "{merged:?}");
        assert!(
            merged.dropped_chunk_maps >= 1 && merged.dropped_vectors >= 1,
            "the old content's map and vector leave: {merged:?}"
        );
        assert_eq!(
            vector_segment_count(&first),
            segments_before - merged.merged + 1,
            "{merged:?}"
        );

        for (plane, checkout, before) in [
            (&first_plane, &first, &first_before),
            (&second_plane, &second, &second_before),
        ] {
            plane.refresh().unwrap();
            assert_eq!(&answers(plane, checkout), before);
            let coverage = plane.coverage(&checkout.view().unwrap()).unwrap();
            assert!(coverage.complete(), "{coverage:?}");
            // Nothing is embedded again.
            let mut idle = Recorder::default();
            fill(plane, &mut idle, 1);
            assert!(idle.texts.is_empty(), "{:?}", idle.texts);
        }
    }

    /// Past [`MERGE_AT`] vector segments, a fill round merges them, so a
    /// fill one file per round leaves a bounded number, and its searches
    /// answer as today's index does over the same vectors.
    #[test]
    fn a_fill_merges_vector_segments_past_the_limit() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        project(&root);
        for index in 0..2 * MERGE_AT {
            extra_file(&root, index, &format!("value ^ {index}"));
        }
        let checkout = bind(store.path(), &root);
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 20_000)
            .with_merge_grace(Duration::ZERO);
        let mut recorder = Recorder::default();
        let report = fill(&plane, &mut recorder, 1);
        assert!(report.segments_published > 2 * MERGE_AT, "{report:?}");
        assert!(report.merges >= 1, "{report:?}");
        assert!(
            vector_segment_count(&checkout) <= MERGE_AT + 1,
            "{report:?}: {}",
            vector_segment_count(&checkout)
        );

        let view = checkout.view().unwrap();
        let files: Vec<PathBuf> = view
            .current_state()
            .paths()
            .iter()
            .filter(|record| is_semantic_path(&record.path))
            .map(|record| root.join(native_path(&record.path).unwrap()))
            .collect();
        let today = SemanticIndex::build(
            &root,
            &files,
            &mut |texts| Recorder::default().embed(texts),
            5,
        )
        .unwrap();
        for query in queries() {
            assert_eq!(
                rows(
                    &plane
                        .search(&view, &query, 1000, &|_| true)
                        .unwrap()
                        .results
                ),
                rows(&today.search_filtered(&query, 1000, |_| true)),
            );
        }
    }

    #[test]
    fn vector_segments_no_checkout_needs_are_retired_after_grace() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        write(
            &root,
            "src/only.rs",
            "pub fn first_version(a: u8) -> u8 {\n    a\n}\n",
        );
        let checkout = bind(store.path(), &root);
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 20_000);
        fill(&plane, &mut Recorder::default(), 10);
        let family_store = aft_store::family::Family::open(store.path(), family()).unwrap();
        let vector_segments = || {
            let snapshot = family_store.snapshot().unwrap();
            let known = checkout.vector_parts().known;
            snapshot
                .manifest()
                .segments()
                .iter()
                .filter(|entry| {
                    let segment = snapshot
                        .open_segment(entry.id, &known, Arc::new(BlockCache::new(1 << 20)))
                        .unwrap();
                    VectorSegment::open(&segment).unwrap().is_some()
                })
                .map(|entry| entry.id)
                .collect::<Vec<_>>()
        };
        let before = vector_segments();
        assert_eq!(before.len(), 1);
        // The only file changes. Its old vectors remain eligible for reuse
        // during grace but are no longer needed once the grace has passed.
        write(
            &root,
            "src/only.rs",
            "pub fn second_version(b: u16) -> u16 {\n    b\n}\n",
        );
        checkout.build().unwrap();
        assert_eq!(vector_segments(), before);
        let snapshot = family_store.snapshot().unwrap();
        let old = snapshot
            .open_segment(
                before[0],
                &checkout.vector_parts().known,
                Arc::new(BlockCache::new(1 << 20)),
            )
            .unwrap();
        let view = checkout.view().unwrap();
        let expiry = old.created_unix_ms() + u64::try_from(MERGE_GRACE.as_millis()).unwrap();
        assert_eq!(
            needed_vector_segments(&[&old], &[view.current_state()], expiry).unwrap(),
            [false]
        );
        // A checkout still holding a content keeps its vectors.
        let mut recorder = Recorder::default();
        fill(&plane, &mut recorder, 10);
        assert!(!recorder.texts.is_empty());
        let kept = vector_segments();
        checkout.build().unwrap();
        assert_eq!(vector_segments(), kept);
    }

    #[test]
    fn sibling_publication_keeps_fresh_maps_for_unpublished_content() {
        let store = tempfile::tempdir().unwrap();
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        write(left.path(), "src/lib.rs", "pub fn before() {}\n");
        write(right.path(), "src/lib.rs", "pub fn sibling() {}\n");
        // Separate layers model processes that cannot see each other's live states.
        let left_checkout = bind(store.path(), left.path());
        let right_checkout = bind(store.path(), right.path());
        write(left.path(), "src/lib.rs", "pub fn still_unpublished() {}\n");
        left_checkout
            .record_paths(&[b"src/lib.rs".to_vec()])
            .unwrap();
        let plane = VectorPlane::new(Arc::clone(&left_checkout), producer(), 20_000);
        assert_eq!(fill(&plane, &mut Recorder::default(), 10).files_filled, 1);

        right_checkout.build().unwrap();
        plane.refresh().unwrap();
        let view = left_checkout.view().unwrap();
        let coverage = plane.coverage(&view).unwrap();
        assert_eq!(coverage.files_embedded, 1);
        assert!(coverage.pending.is_empty());
    }

    #[test]
    fn fill_survey_loads_only_admitted_maps_but_search_sees_all() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        write(&root, "a.rs", "pub fn alpha() {\n    one();\n}\n");
        write(&root, "b.rs", "pub fn bravo() {\n    two();\n}\n");
        let checkout = bind(store.path(), &root);
        let uncapped = VectorPlane::new(Arc::clone(&checkout), producer(), 2);
        let report = fill(&uncapped, &mut Recorder::default(), 10);
        assert_eq!(report.error, None);

        let capped = VectorPlane::new(Arc::clone(&checkout), producer(), 1);
        let view = checkout.view().unwrap();
        let loaded = capped.load().unwrap();
        SURVEY_MAP_LOADS.with(|loads| loads.set(0));
        let queue = FillQueue::survey(&view, &loaded, 1, None, false).unwrap();
        assert_eq!((queue.files, queue.admitted, queue.embedded), (2, 1, 1));
        assert!(queue.pending.is_empty());
        assert_eq!(SURVEY_MAP_LOADS.with(std::cell::Cell::get), 1);

        let results = capped
            .search(&view, &vector_of_tie(), 10, &|_| true)
            .unwrap()
            .results;
        assert!(results.iter().any(|result| result.file.ends_with("b.rs")));
    }

    #[test]
    fn coverage_and_progress_are_reported_honestly() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        // In path order: a.rs, b.rs (not UTF-8), c.rs (one chunk the
        // embedder refuses), d.yaml (too large), e.rs and f.rs.
        write(&root, "a.rs", "pub fn alpha() {\n    one();\n}\n");
        std::fs::write(root.join("b.rs"), b"pub fn beta() {\n    \xff\xfe();\n}\n").unwrap();
        write(
            &root,
            "c.rs",
            "pub fn refuse_me() {\n    two();\n}\n\npub fn gamma() {\n    three();\n}\n",
        );
        let line = "key: value with some words in it\n";
        write(&root, "d.yaml", &line.repeat((5 << 20) / line.len()));
        write(&root, "e.rs", "pub fn epsilon() {\n    five();\n}\n");
        write(&root, "f.rs", "pub fn phi() {\n    six();\n}\n");
        let checkout = bind(store.path(), &root);
        let view = checkout.view().unwrap();
        let path = |name: &str| root.join(name);

        // Three files admitted; nothing embedded yet.
        let capped = VectorPlane::new(Arc::clone(&checkout), producer(), 3);
        let coverage = capped.coverage(&view).unwrap();
        assert_eq!(coverage.files, 6);
        assert_eq!(
            coverage.pending,
            vec![path("a.rs"), path("b.rs"), path("c.rs")]
        );
        assert_eq!(coverage.files_too_large, 1, "{coverage:?}");
        assert_eq!(coverage.past_cap, 2);
        assert_eq!((coverage.chunks, coverage.chunks_embedded), (0, 0));
        assert!(!coverage.complete());
        assert!(capped
            .search(&view, &vector_of_tie(), 5, &|_| true)
            .unwrap()
            .results
            .is_empty());

        // The embedder fails after its first batch: what was finished is
        // published and the rest stays pending.
        let mut calls = 0;
        let mut failing = |texts: Vec<String>| {
            calls += 1;
            if calls > 1 {
                return Err("backend unreachable".to_string());
            }
            Ok(texts.iter().map(|text| vector_of(text)).collect())
        };
        let report = capped
            .fill(
                &mut failing,
                FillBudget {
                    max_batch: 1,
                    files_per_round: 10,
                },
                &mut |_| {},
            )
            .unwrap();
        assert_eq!(report.error.as_deref(), Some("backend unreachable"));
        assert!(report.files_left >= 1, "{report:?}");
        // The file that cannot be chunked needs no embedder: it is recorded.
        assert_eq!(report.files_failed, 1, "{report:?}");
        let coverage = capped.coverage(&view).unwrap();
        assert!(!coverage.pending.is_empty(), "{coverage:?}");

        // A fill that refuses one text, one file per round.
        let mut progress = Vec::new();
        let mut refusing = |texts: Vec<String>| {
            // Only the symbol's own chunk: the file's summary names it too.
            let refused = |text: &str| text.starts_with("name:refuse_me ");
            crate::semantic_index::report_build_rows_for_test(&texts, |text| {
                refused(text).then(|| "provider refused the input".to_string())
            });
            Ok::<_, String>(
                texts
                    .iter()
                    .map(|text| {
                        if refused(text) {
                            Vec::new()
                        } else {
                            vector_of(text)
                        }
                    })
                    .collect(),
            )
        };
        let report = capped
            .fill(
                &mut refusing,
                FillBudget {
                    max_batch: 8,
                    files_per_round: 1,
                },
                &mut |step| progress.push(step),
            )
            .unwrap();
        assert_eq!(report.error, None, "{report:?}");
        assert_eq!(report.files_admitted, 3);
        assert_eq!(report.chunks_refused, 1, "{report:?}");
        assert_eq!(
            report.files_queued, 2,
            "b.rs was recorded by the first fill"
        );
        assert_eq!(
            progress.last().map(|step| step.files_done),
            Some(report.files_queued)
        );
        assert!(progress
            .windows(2)
            .all(|pair| pair[0].files_done <= pair[1].files_done));
        let coverage = capped.coverage(&view).unwrap();
        assert!(coverage.pending.is_empty(), "{coverage:?}");
        assert_eq!(coverage.past_cap, 2);
        assert_eq!(coverage.files_failed.len(), 1, "{coverage:?}");
        assert_eq!(coverage.files_failed[0].0, path("b.rs"));
        assert!(
            coverage.files_failed[0].1.to_lowercase().contains("utf-8"),
            "{coverage:?}"
        );
        assert_eq!(
            coverage.chunks_failed,
            vec![(
                path("c.rs"),
                "refuse_me".to_string(),
                "provider refused the input".to_string()
            )]
        );
        assert_eq!(coverage.files_embedded, 2, "a.rs and c.rs");
        assert_eq!(coverage.chunks, coverage.chunks_embedded + 1);
        assert!(!coverage.complete(), "files past the cap are not embedded");
        // The refused chunk is never returned, and never sent again.
        let results = capped
            .search(&view, &vector_of_tie(), 100, &|_| true)
            .unwrap()
            .results;
        assert!(results.iter().all(|result| result.name != "refuse_me"));
        let mut recorder = Recorder::default();
        fill(&capped, &mut recorder, 10);
        assert!(recorder.texts.is_empty(), "{:?}", recorder.texts);

        // With the cap raised, the rest is embedded and coverage completes.
        let open = VectorPlane::new(Arc::clone(&checkout), producer(), 20_000);
        let report = fill(&open, &mut recorder, 10);
        assert_eq!(report.files_queued, 2, "{report:?}");
        let coverage = open.coverage(&view).unwrap();
        assert!(coverage.complete(), "{coverage:?}");
        assert_eq!(coverage.files_embedded, 4);
        // Files past one plane's cap are searched once another embedded them.
        let names: BTreeSet<String> = capped
            .search(&view, &vector_of_tie(), 100, &|_| true)
            .unwrap()
            .results
            .into_iter()
            .map(|result| result.name)
            .collect();
        assert!(
            names.contains("epsilon") && names.contains("phi"),
            "{names:?}"
        );
        assert_eq!(capped.coverage(&view).unwrap().past_cap, 0);
    }

    #[test]
    fn an_edit_is_searched_at_its_new_content_once_filled() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        project(&root);
        let checkout = bind(store.path(), &root);
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 20_000);
        fill(&plane, &mut Recorder::default(), 10);
        write(
            &root,
            "src/util.rs",
            "pub fn renamed_after_edit() {\n    println!(\"edited\");\n}\n",
        );
        checkout.record_paths(&[b"src/util.rs".to_vec()]).unwrap();
        let view = checkout.view().unwrap();
        let coverage = plane.coverage(&view).unwrap();
        assert_eq!(
            coverage.pending,
            vec![root.join("src/util.rs")],
            "{coverage:?}"
        );
        let names = |view: &CheckoutView| {
            plane
                .search(view, &[0.0; DIMENSIONS], 1000, &|_| true)
                .unwrap()
                .results
                .into_iter()
                .map(|result| result.name)
                .collect::<BTreeSet<_>>()
        };
        // The old content's chunks are not the file's any more.
        assert!(!names(&view).contains("twin"));
        let mut recorder = Recorder::default();
        let report = fill(&plane, &mut recorder, 10);
        assert_eq!(report.files_queued, 1, "{report:?}");
        let view = checkout.view().unwrap();
        assert!(plane.coverage(&view).unwrap().complete());
        assert!(names(&view).contains("renamed_after_edit"));
    }

    /// A refresh or search after nothing new was published opens no store
    /// file. The test swaps the newest manifest for a directory of the same
    /// name, which any attempt to read it as a record fails on, while the
    /// directory listing still shows the name.
    #[test]
    fn a_refresh_with_nothing_published_opens_no_store_file() {
        let store = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        project(&root);
        let checkout = bind(store.path(), &root);
        let plane = VectorPlane::new(Arc::clone(&checkout), producer(), 20_000);
        fill(&plane, &mut Recorder::default(), 10);
        plane.refresh().unwrap();
        let generation = plane.loaded.lock().unwrap().generation;
        assert!(generation > Generation::EMPTY);
        let family_dir = checkout.vector_parts().family.dir().to_path_buf();
        let manifest = family_dir.join(format!("MANIFEST-{}", generation.get()));
        std::fs::remove_file(&manifest).unwrap();
        std::fs::create_dir(&manifest).unwrap();
        let view = checkout.view().unwrap();
        for _ in 0..3 {
            plane.refresh().unwrap();
            plane
                .search(&view, &[0.0; DIMENSIONS], 5, &|_| true)
                .unwrap();
        }
        assert_eq!(plane.loaded.lock().unwrap().generation, generation);

        // A newer manifest is still noticed: one numbered above the loaded
        // generation is opened, and a torn one is skipped as before.
        std::fs::write(
            family_dir.join(format!("MANIFEST-{}", generation.get() + 1)),
            b"torn",
        )
        .unwrap();
        assert!(checkout
            .vector_parts()
            .family
            .has_manifest_above(generation)
            .unwrap());
        assert!(
            plane.refresh().is_err(),
            "the newest valid manifest is now unreadable"
        );
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static STATUS_MEMBER_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn status_member_builds_for_test() -> usize {
    STATUS_MEMBER_BUILDS.with(|count| count.replace(0))
}
