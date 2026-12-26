//! A checkout's call graph stored in a segment and read back as slices.
//!
//! The segment holds the content record of every parsed file and one
//! fragment per file: the file's resolution, keyed by its record and path,
//! stored with the file's slice as a record ([`FileSlice::encode`]).
//! Each fragment carries the terms queries find fragments by (the targets
//! its calls reach, its reference and symbol names, its language), so a
//! query reads only the fragments that can hold its answer. A reader maps the
//! checkout's paths to their record and fragment once, and decodes a file's
//! slice record the first time a query reads it; a segment written without
//! slice records has each slice assembled from the content record and the
//! fragment instead.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use aft_store::content::{
    CallSymbols, ContentRecord, ContentSectionsBuilder, ContentSegment, RecordKey,
};
use aft_store::graph::{
    FragmentKey, FragmentTerms, GraphSectionsBuilder, GraphSectionsSpill, GraphSegment,
    PackedFragment, TermKind,
};
use aft_store::ids::{Digest128, SegmentId};
use aft_store::names::PathName;
use aft_store::segment::{KnownSection, Segment, SegmentMeta, SegmentWriter};
use aft_store::shared_list::{BlockTable, BlocksMemory, ListEntry, SharedList};

use super::callgraph::{CheckoutInputs, EncodedResolution, FileResolution};
use super::checkout::DataError;
use super::content::{blob_from_record, blob_reference};
use super::overlay::EncodedSlice;
use super::query::{symbol_keys, SliceSource};
use super::slice::FileSlice;
use crate::callgraph_store::fact_answers::FactQuestion;
use crate::callgraph_store::join::dispatch::dependency;
use crate::callgraph_store::join::{BlobRef, CallgraphBlob};

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static INJECTED_FAILURES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Makes every stored graph read on this thread report `failures` as read
/// failures, as if loading those slices had failed, until the guard drops.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn inject_read_failures_for_test(failures: Vec<String>) -> impl Drop {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            INJECTED_FAILURES.with(|injected| injected.borrow_mut().clear());
        }
    }
    INJECTED_FAILURES.with(|injected| *injected.borrow_mut() = failures);
    Clear
}

/// The sections a call-graph segment holds.
#[must_use]
#[doc(hidden)]
pub fn known_sections() -> Vec<KnownSection> {
    aft_store::content::KNOWN
        .into_iter()
        .chain(aft_store::graph::KNOWN)
        .chain(aft_store::graph::KNOWN_OPTIONAL)
        .collect()
}

/// The key of a fragment: the file's record and path, the fragment's own
/// bytes, and the paths its recorded reads consulted (`subjects`, sorted).
/// Two checkouts can resolve the same content at the same path differently
/// (their other files differ), so the bytes are part of the key. They can
/// also record the same answers through different paths, for example
/// different symlink chains to one target; an update finds the files a
/// change reaches by those paths, so each checkout needs its own. Two
/// checkouts that resolved a file the same way through the same paths
/// share one fragment.
#[must_use]
pub(crate) fn fragment_key(
    record_key: &str,
    path: &str,
    bytes: &[u8],
    subjects: &[&[u8]],
) -> FragmentKey {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"aft call-graph fragment 3\0");
    hasher.update(record_key.as_bytes());
    hasher.update(b"\0");
    hasher.update(path.as_bytes());
    hasher.update(b"\0");
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
    for subject in subjects {
        hasher.update(&(subject.len() as u64).to_le_bytes());
        hasher.update(subject);
    }
    FragmentKey::from_digest(Digest128::from_hash(&hasher.finalize()))
}

type CallgraphParse = crate::callgraph_store::join::ParseBlob;
type Term<'r> = (TermKind, Cow<'r, [u8]>);
type FactSubjects<'r> = HashMap<&'r FactQuestion, Vec<Vec<u8>>>;

macro_rules! slice_span {
    ($part:ident, $work:expr) => {{
        #[cfg(all(test, target_os = "linux", feature = "test-hooks"))]
        {
            use super::checkout::refresh_cost_measure::slice_measure;
            slice_measure::span(&slice_measure::$part, || $work)
        }
        #[cfg(not(all(test, target_os = "linux", feature = "test-hooks")))]
        {
            $work
        }
    }};
}

/// The terms queries find a slice's fragment by.
fn slice_terms(slice: &FileSlice) -> Vec<Term<'static>> {
    let mut terms = vec![(
        TermKind::Language,
        slice.language().as_bytes().to_vec().into(),
    )];
    for edge in slice.edges() {
        terms.push((
            TermKind::CallTarget,
            call_target(edge.target_file(), edge.target_symbol()).into(),
        ));
    }
    for reference in slice.references() {
        if let Some(name) = reference.short_name() {
            terms.push((TermKind::ReferenceName, name.as_bytes().to_vec().into()));
        }
    }
    for name in symbol_keys(slice) {
        terms.push((TermKind::SymbolName, name.into_bytes().into()));
    }
    terms
}

/// The terms that file a resolution under what it recorded as its inputs,
/// so an update finds the files a change can reach without reading every
/// fragment. Each kind matches what the incremental engine keeps in memory
/// for the same resolution. The method-call sites' input keys are read from
/// `site_dependencies`, not from the resolution, whose own may be older.
/// `subjects` memoises what each recorded read consulted, since many files
/// record the same reads.
fn input_terms<'r>(
    resolution: &'r FileResolution,
    site_dependencies: &'r BTreeSet<String>,
    facts: &super::callgraph::CheckoutFacts<'_>,
    subjects: &mut FactSubjects<'r>,
    terms: &mut Vec<Term<'r>>,
) {
    let binding = &resolution.binding;
    for key in binding.binding_keys() {
        terms.push((TermKind::BindingKey, key.into_bytes().into()));
    }
    for key in &binding.dependencies {
        terms.push((TermKind::ResolutionKey, key.as_bytes().into()));
    }
    let mut questions = binding
        .answers()
        .map(|(question, _)| question)
        .collect::<Vec<_>>();
    if let Some(dispatch) = &resolution.dispatch {
        let trace = &dispatch.trace;
        for key in trace
            .dependencies()
            .into_iter()
            .chain(trace.probes().iter().cloned())
        {
            terms.push((TermKind::DispatchKey, key.into_bytes().into()));
        }
        questions.extend(trace.answers.keys());
    }
    // The resolution outlives the term writer, so its keys need not be copied.
    terms.extend(
        site_dependencies
            .iter()
            .map(|key| (TermKind::SiteKey, Cow::Borrowed(key.as_bytes()))),
    );
    terms.extend(resolution.methods.dependencies.iter().map(|key| {
        let key = dependency::read_by_rows(key).into_bytes();
        (TermKind::SiteKey, Cow::Owned(key))
    }));
    let mut seen = BTreeSet::new();
    if binding.unattributed {
        terms.push((
            TermKind::FactSubject,
            super::incremental::UNATTRIBUTED_TERM.into(),
        ));
    }
    for question in questions {
        let filed = subjects.entry(question).or_insert_with(|| {
            super::subjects::subjects(question, facts)
                .iter()
                .map(super::subjects::Subject::term)
                .collect()
        });
        for term in filed.iter() {
            if !seen.contains(term) {
                seen.insert(term.clone());
            }
        }
    }
    // Both the fragment key and the posting writers order these terms before
    // storing them, so the set can hand off its owned bytes directly.
    terms.extend(
        seen.into_iter()
            .map(|term| (TermKind::FactSubject, term.into())),
    );
}

/// The terms that find a file by the methods it declares and, for Go, by
/// the methods its interfaces require: what the method-call resolver looks
/// files up by (see `callgraph::MethodCallInputs`).
fn method_terms(parse: &CallgraphParse) -> Vec<Term<'static>> {
    let mut terms = Vec::new();
    for method in &parse.dispatch.methods {
        terms.push((TermKind::MethodName, method.name.as_bytes().to_vec().into()));
    }
    if let Some(facts) = &parse.dispatch.static_facts {
        terms.extend(
            facts
                .type_keys(&parse.language)
                .map(|key| (TermKind::StaticType, key.into_bytes().into())),
        );
    }
    if parse.language == "go" {
        for method in &parse.dispatch.methods {
            if parse
                .dispatch
                .types
                .iter()
                .any(|ty| ty.interface && ty.name == method.owner)
            {
                terms.push((TermKind::GoRequired, method.name.as_bytes().to_vec().into()));
            }
        }
    }
    terms
}

/// Every term `slice`'s fragment is filed under. `resolution` is what the slice
/// was built from, with `site_dependencies` in place of its own.
fn fragment_terms<'r>(
    parse: &CallgraphParse,
    slice: &FileSlice,
    resolution: &'r FileResolution,
    site_dependencies: &'r BTreeSet<String>,
    inputs: &CheckoutInputs,
    subjects: &mut FactSubjects<'r>,
) -> Vec<Term<'r>> {
    let facts = super::callgraph::CheckoutFacts { inputs };
    let mut terms: Vec<Term<'r>> = slice_span!(SLICE_TERMS, slice_terms(slice));
    {
        #[cfg(test)]
        let _phase = super::checkout::publication_tests::phase("sections.input_terms");
        slice_span!(
            INPUT_TERMS,
            input_terms(resolution, site_dependencies, &facts, subjects, &mut terms)
        );
    }
    terms.extend(slice_span!(METHOD_TERMS, method_terms(parse)));
    terms
}

/// [`fragment_key`] of a fragment filed under `terms`.
fn key_with_terms(record_key: &str, file: &str, bytes: &[u8], terms: &[Term<'_>]) -> FragmentKey {
    let mut fact_subjects = terms
        .iter()
        .filter(|(kind, _)| *kind == TermKind::FactSubject)
        .map(|(_, term)| term.as_ref())
        .collect::<Vec<_>>();
    fact_subjects.sort_unstable();
    fact_subjects.dedup();
    fragment_key(record_key, file, bytes, &fact_subjects)
}

/// The key and terms a publication stores one file's fragment under. A
/// refresh makes them while it holds the file's parse, slice and resolution
/// decoded, so the publication need not decode them again.
///
/// The terms name the paths the file's recorded reads consulted. An edit
/// elsewhere can move those paths and leave the resolution as it is; the
/// refresh of that edit then drops this, and the publication works both out
/// again.
pub(crate) struct FiledFragment {
    key: FragmentKey,
    terms: Arc<FragmentTerms>,
}

aft_store::heap_bytes_of_fields!(FiledFragment { key, terms });

impl FiledFragment {
    /// For `file`'s `resolution`, taken with `site_dependencies` in place of
    /// its own and encoded as `bytes`, and the `slice` built from it.
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one input of the fragment"
    )]
    pub(super) fn of(
        inputs: &CheckoutInputs,
        file: &str,
        record_key: &str,
        parse: &CallgraphParse,
        slice: &FileSlice,
        resolution: &FileResolution,
        site_dependencies: &BTreeSet<String>,
        bytes: &[u8],
    ) -> Self {
        let mut subjects = HashMap::new();
        let terms = fragment_terms(
            parse,
            slice,
            resolution,
            site_dependencies,
            inputs,
            &mut subjects,
        );
        Self {
            key: key_with_terms(record_key, file, bytes, &terms),
            terms: Arc::new(FragmentTerms::of(
                terms.iter().map(|(kind, term)| (*kind, term.as_ref())),
            )),
        }
    }
}

/// One file's fragment as a refresh left it, for a publication to write.
pub(crate) struct RefreshedFragment {
    pub(crate) resolution: Arc<EncodedResolution>,
    /// The rest of the fragment, when the refresh made it and it still holds.
    pub(crate) filed: Option<(Arc<FiledFragment>, Arc<EncodedSlice>)>,
}

fn call_target(file: &str, symbol: &str) -> Vec<u8> {
    format!("{file}\0{symbol}").into_bytes()
}

/// Writes the call graph of a checkout into a new segment at `path`.
/// `records` holds the content record of every parse, by its key. Returns
/// each file's fragment key, which the checkout's state records.
///
/// # Errors
///
/// When the segment cannot be written.
#[doc(hidden)]
pub fn write_segment(
    path: &Path,
    meta: SegmentMeta,
    inputs: &CheckoutInputs,
    resolved: &BTreeMap<String, FileResolution>,
    records: &HashMap<String, (RecordKey, Arc<ContentRecord>)>,
) -> Result<BTreeMap<String, FragmentKey>, DataError> {
    let mut writer = SegmentWriter::create(path, meta).map_err(DataError::store)?;
    let keys = write_sections(&mut writer, inputs, resolved, records, true, None, None)?;
    writer.finish().map_err(DataError::store)?;
    Ok(keys)
}

/// Writes the content records and fragments of `resolved`'s files into
/// `writer`, as [`write_segment`] does, for a segment that may hold other
/// planes' sections too. Returns each file's fragment key. With
/// `all_records`, every file's content record must be in `records`;
/// without, a file whose record is missing keeps the one already stored.
///
/// `encoded` is a content builder that already holds every record the
/// segment needs, encoded while the caller let the decoded records go; the
/// records are then not read from `records`.
///
/// # Errors
///
/// When a file has no content record and `all_records` asks for one, or
/// the sections cannot be written.
pub(crate) fn write_sections<R: std::borrow::Borrow<FileResolution>>(
    writer: &mut SegmentWriter,
    inputs: &CheckoutInputs,
    resolved: &BTreeMap<String, R>,
    records: &HashMap<String, (RecordKey, Arc<ContentRecord>)>,
    all_records: bool,
    encoded: Option<ContentSectionsBuilder>,
    memory: Option<&mut Vec<(String, usize)>>,
) -> Result<BTreeMap<String, FragmentKey>, DataError> {
    let mut sections = SectionsWriter::new(&inputs.state, records, all_records, encoded);
    for (file, resolution) in resolved {
        sections.add(inputs, file, std::borrow::Borrow::borrow(resolution))?;
    }
    sections.finish(writer, memory)
}

/// One file's fragment, built and not yet added to a [`SectionsWriter`].
struct BuiltFragment<'r> {
    fragment: FragmentKey,
    bytes: Vec<u8>,
    /// The file's slice as a record ([`FileSlice::encode`]).
    slice: Vec<u8>,
    terms: Vec<Term<'r>>,
}

/// [`write_sections`] one file at a time: each file's fragment is built as
/// its resolution arrives, so the caller can let the resolution go at once
/// rather than hold every file's until the segment is written.
pub(crate) struct SectionsWriter<'i> {
    records: &'i HashMap<String, (RecordKey, Arc<ContentRecord>)>,
    all_records: bool,
    /// Whether `content` came with every record already in it.
    prebuilt: bool,
    content: ContentOutput,
    graph: GraphOutput,
    keys: BTreeMap<String, FragmentKey>,
    /// The file a test's build stores damaged, read from [`DAMAGED_FRAGMENT`]
    /// where the writer is made: a cold build adds fragments from the
    /// resolver's threads, which do not see the test's thread-local.
    #[cfg(test)]
    damaged: Option<String>,
    #[cfg(test)]
    legacy: bool,
}

/// The records a [`SectionsWriter`] writes into the content sections: held
/// encoded in memory, or staged on disk by a cold build's scan.
enum ContentOutput {
    Built(ContentSectionsBuilder),
    Staged(StagedContent),
}

/// Every record a cold build's scan staged, by key (see `staged_records`).
pub(crate) struct StagedContent {
    pub(crate) records: Arc<super::checkout::staged_records::StagedRecords>,
    pub(crate) units: BTreeMap<RecordKey, super::checkout::staged_records::StagedAt>,
}

impl ContentOutput {
    /// Adds a record a writer takes one at a time. A staged writer is given
    /// every record up front and never takes one.
    fn add(&mut self, key: RecordKey, record: &ContentRecord) {
        match self {
            Self::Built(content) => content.add(key, record),
            Self::Staged(_) => debug_assert!(false, "a staged writer takes no records"),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Built(content) => content.len(),
            Self::Staged(staged) => staged.units.len(),
        }
    }

    fn retain(&mut self, mut keep: impl FnMut(RecordKey) -> bool) {
        match self {
            Self::Built(content) => content.retain(keep),
            Self::Staged(staged) => staged.units.retain(|key, _| keep(*key)),
        }
    }

    fn write(self, writer: &mut SegmentWriter) -> Result<(), DataError> {
        match self {
            Self::Built(content) => content.write(writer).map_err(DataError::store),
            Self::Staged(staged) => {
                // A staged record that could not be read fails the build
                // before anything built from it is written.
                staged.records.check().map_err(DataError::Damaged)?;
                staged
                    .records
                    .write_sections(writer, staged.units.into_iter())
            }
        }
    }
}

impl aft_store::heap::HeapBytes for ContentOutput {
    fn heap_bytes(&self, seen: &mut aft_store::heap::Seen) -> usize {
        match self {
            Self::Built(content) => content.heap_bytes(seen),
            Self::Staged(staged) => {
                aft_store::heap::btree_bytes(
                    staged.units.len(),
                    std::mem::size_of::<RecordKey>()
                        + std::mem::size_of::<super::checkout::staged_records::StagedAt>(),
                ) + staged.records.heap_bytes(seen)
            }
        }
    }
}

enum GraphOutput {
    Buffered(GraphSectionsBuilder),
    Streamed(std::sync::Mutex<GraphSectionsSpill>),
}

impl GraphOutput {
    fn len(&mut self) -> usize {
        match self {
            Self::Buffered(graph) => graph.len(),
            Self::Streamed(graph) => graph.get_mut().expect("graph spill lock").len(),
        }
    }

    fn retain(&mut self, keep: impl FnMut(FragmentKey) -> bool) {
        match self {
            Self::Buffered(graph) => graph.retain(keep),
            Self::Streamed(graph) => graph.get_mut().expect("graph spill lock").retain(keep),
        }
    }
}

impl<'i> SectionsWriter<'i> {
    #[cfg(test)]
    pub(super) fn keys_for_test(&self) -> &BTreeMap<String, FragmentKey> {
        &self.keys
    }
    /// A writer for the files of a checkout in `state`, taking their content
    /// records from `records`, or from `encoded` when given (see
    /// [`write_sections`]).
    pub(crate) fn new(
        state: &aft_store::checkout::CheckoutState,
        records: &'i HashMap<String, (RecordKey, Arc<ContentRecord>)>,
        all_records: bool,
        encoded: Option<ContentSectionsBuilder>,
    ) -> Self {
        let encoded_given = encoded.is_some();
        Self::with_content(
            state,
            records,
            all_records,
            encoded.map_or_else(
                || ContentOutput::Built(ContentSectionsBuilder::default()),
                ContentOutput::Built,
            ),
            encoded_given,
        )
    }

    /// A writer whose content sections are copied from the records a cold
    /// build's scan staged, which are every record the segment needs.
    pub(crate) fn staged(
        state: &aft_store::checkout::CheckoutState,
        records: &'i HashMap<String, (RecordKey, Arc<ContentRecord>)>,
        staged: StagedContent,
    ) -> Self {
        Self::with_content(state, records, true, ContentOutput::Staged(staged), true)
    }

    fn with_content(
        state: &aft_store::checkout::CheckoutState,
        records: &'i HashMap<String, (RecordKey, Arc<ContentRecord>)>,
        all_records: bool,
        mut content: ContentOutput,
        prebuilt: bool,
    ) -> Self {
        // Configuration files' records too, so a reader of the segment can
        // give the resolver the same configuration bytes the build read.
        for record in state.paths() {
            if prebuilt || !super::content::is_config_language(&record.language) {
                continue;
            }
            let key = super::content::record_key(record.content, &record.language);
            if let Some((record_key, stored)) = records.get(&key.digest().to_string()) {
                content.add(*record_key, stored);
            }
        }
        Self {
            records,
            all_records,
            prebuilt,
            content,
            graph: GraphOutput::Buffered(GraphSectionsBuilder::new()),
            keys: BTreeMap::new(),
            #[cfg(test)]
            damaged: DAMAGED_FRAGMENT.with(|damaged| damaged.borrow().clone()),
            #[cfg(test)]
            legacy: LEGACY_FRAGMENTS.with(std::cell::Cell::get),
        }
    }

    /// Cold builds append packed output while each resolver thread owns it.
    pub(crate) fn stream(&mut self, spill: GraphSectionsSpill) {
        self.graph = GraphOutput::Streamed(std::sync::Mutex::new(spill));
    }

    /// Adds `file`'s record and fragment, reading its parse and the
    /// checkout's facts from `inputs`.
    ///
    /// # Errors
    ///
    /// When the file has no content record and the writer needs one.
    pub(crate) fn add(
        &mut self,
        inputs: &CheckoutInputs,
        file: &String,
        resolution: &FileResolution,
    ) -> Result<(), DataError> {
        let built = self.built(inputs, file, resolution, &mut HashMap::new())?;
        self.insert(inputs, file, built).map_err(DataError::Damaged)
    }

    /// [`Self::add`] for a file a refresh resolved. What the refresh encoded
    /// is written as it is; only a file whose terms no longer hold is decoded
    /// and built again.
    ///
    /// # Errors
    ///
    /// As [`Self::add`].
    pub(crate) fn add_refreshed(
        &mut self,
        inputs: &CheckoutInputs,
        file: &String,
        refreshed: &RefreshedFragment,
    ) -> Result<(), DataError> {
        // A test's altered fragments are made where fragments are built.
        #[cfg(test)]
        let altered = self.legacy
            || self.damaged.as_deref() == Some(file.as_str())
            || BUILD_AGAIN.with(std::cell::Cell::get);
        #[cfg(not(test))]
        let altered = false;
        match (&refreshed.filed, &mut self.graph) {
            (Some((filed, slice)), GraphOutput::Buffered(graph)) if self.prebuilt && !altered => {
                self.keys.insert(file.clone(), filed.key);
                let (bytes, slice) = (Arc::clone(&refreshed.resolution), Arc::clone(slice));
                graph.add_shared(filed.key, bytes, slice, Arc::clone(&filed.terms));
                Ok(())
            }
            _ => self.add(inputs, file, &refreshed.resolution.decode(file)),
        }
    }

    /// [`Self::add`] for a batch of files, whose fragments are built in
    /// parallel and added in the batch's order. The fragments are the same
    /// as one at a time: the memo each thread keeps only caches answers.
    ///
    /// # Errors
    ///
    /// As [`Self::add`].
    pub(crate) fn add_batch(
        &mut self,
        inputs: &CheckoutInputs,
        files: Vec<(String, FileResolution)>,
    ) -> Result<(), DataError> {
        use rayon::prelude::*;
        let this = &*self;
        let carry = crate::alloc_trace::carry();
        let built = files
            .par_iter()
            .map_init(HashMap::new, |subjects, (file, resolution)| {
                let _label = carry.enter();
                let build = || this.built(inputs, file, resolution, subjects);
                #[cfg(all(test, target_os = "linux", feature = "test-hooks"))]
                return super::checkout::refresh_cost_measure::slice_measure::worker(build);
                #[cfg(not(all(test, target_os = "linux", feature = "test-hooks")))]
                {
                    let mut build = build;
                    build()
                }
            })
            .collect::<Result<Vec<_>, DataError>>()?;
        let insert = || {
            for ((file, _), built) in files.iter().zip(built) {
                self.insert(inputs, file, built)
                    .map_err(DataError::Damaged)?;
            }
            Ok(())
        };
        #[cfg(all(test, target_os = "linux", feature = "test-hooks"))]
        return super::checkout::refresh_cost_measure::slice_measure::insert(insert);
        #[cfg(not(all(test, target_os = "linux", feature = "test-hooks")))]
        insert()
    }

    /// `file`'s fragment key, bytes and terms.
    fn built<'r>(
        &self,
        inputs: &CheckoutInputs,
        file: &String,
        resolution: &'r FileResolution,
        subjects: &mut FactSubjects<'r>,
    ) -> Result<BuiltFragment<'r>, DataError> {
        #[cfg(test)]
        FRAGMENTS_BUILT.with(|built| built.set(built.get() + 1));
        // Publication reads each fragment's parse once. Keeping newly decoded
        // parses in the shared input slots would retain them in the kept engine,
        // even after a broad refresh had released its decoded parses.
        // A failed stored read returns an empty parse with an empty key. It
        // must fail publication, not serialize that fallback as a valid graph.
        let (key, parse) = slice_span!(
            PARSE_READ,
            inputs
                .parses
                .read(file)
                .filter(|(key, _)| !key.is_empty())
                .ok_or_else(|| {
                    DataError::Damaged(format!(
                        "parse of {file}: the stored parse could not be read"
                    ))
                })
        )?;
        let slice = slice_span!(
            SLICE_BUILD,
            FileSlice::build(file, &key, &parse, resolution)
        );
        let terms = fragment_terms(
            &parse,
            &slice,
            resolution,
            &resolution.site_dependencies,
            inputs,
            subjects,
        );
        let bytes = slice_span!(FRAGMENT_ENCODE, super::fragment::encode(resolution));
        #[cfg(test)]
        let bytes = if self.legacy {
            super::fragment::encode_legacy(resolution)
        } else {
            bytes
        };
        // A test stores a fragment that does not decode, as a damaged one
        // reads back.
        #[cfg(test)]
        let bytes = if self.damaged.as_deref() == Some(file.as_str()) {
            vec![0xFF, 0x00]
        } else {
            bytes
        };
        let fragment = slice_span!(FRAGMENT_KEY, key_with_terms(&key, file, &bytes, &terms));
        let mut built = BuiltFragment {
            fragment,
            bytes,
            slice: slice_span!(SLICE_ENCODE, slice.encode()),
            terms,
        };
        if let GraphOutput::Streamed(spill) = &self.graph {
            let packed = slice_span!(
                PACK,
                PackedFragment::new(
                    &built.bytes,
                    &built.slice,
                    built
                        .terms
                        .iter()
                        .map(|(kind, term)| (*kind, term.as_ref())),
                )
            );
            slice_span!(PACK, {
                built.bytes = Vec::new();
                built.slice = Vec::new();
                built.terms = Vec::new();
            });
            let mut spill = slice_span!(SPILL_LOCK, spill.lock().expect("graph spill lock"));
            slice_span!(SPILL_ADD, spill.add(fragment, packed)).map_err(DataError::store)?;
        }
        Ok(built)
    }

    /// Adds `file`'s content record, when the writer takes records one at a
    /// time, and its built fragment.
    fn insert(
        &mut self,
        inputs: &CheckoutInputs,
        file: &String,
        built: BuiltFragment<'_>,
    ) -> Result<(), String> {
        // A segment holding only what changed since a publication writes
        // the records of changed contents; an unchanged one stays where the
        // publication stored it.
        let key = inputs
            .parses
            .key(file)
            .ok_or_else(|| format!("{file} is not a parsed file"))?;
        match self.records.get(&key) {
            _ if self.prebuilt => {}
            Some((record_key, record)) => self.content.add(*record_key, record),
            None if self.all_records => return Err(format!("no content record for {file}")),
            None => {}
        }
        self.keys.insert(file.clone(), built.fragment);
        if let GraphOutput::Buffered(graph) = &mut self.graph {
            graph.add_with_slice(
                built.fragment,
                built.bytes,
                built.slice,
                built
                    .terms
                    .iter()
                    .map(|(kind, term)| (*kind, term.as_ref())),
            );
        }
        Ok(())
    }

    /// Packs the fragments `wanted` accepts now rather than in
    /// [`Self::finish`], which runs while the store's writer is held.
    pub(crate) fn pack(&mut self, wanted: impl FnMut(FragmentKey) -> bool) {
        if let GraphOutput::Buffered(graph) = &mut self.graph {
            graph.pack(wanted);
        }
    }

    /// Leaves out of the segment the records and fragments `held` says the
    /// family already stores elsewhere. Each file still gets its fragment's
    /// key, so the checkout's state names it wherever it is stored. Returns
    /// how many records and fragments were left out.
    pub(crate) fn leave_out(
        &mut self,
        mut held_record: impl FnMut(RecordKey) -> bool,
        mut held_fragment: impl FnMut(FragmentKey) -> bool,
    ) -> (usize, usize) {
        let (records, fragments) = (self.content.len(), self.graph.len());
        self.content.retain(|key| !held_record(key));
        self.graph.retain(|key| !held_fragment(key));
        (records - self.content.len(), fragments - self.graph.len())
    }

    /// Writes the content and graph sections into `writer`, adding to
    /// `memory`, when given, what the two held. Returns each file's fragment
    /// key.
    ///
    /// # Errors
    ///
    /// When the sections cannot be written.
    pub(crate) fn finish(
        mut self,
        writer: &mut SegmentWriter,
        memory: Option<&mut Vec<(String, usize)>>,
    ) -> Result<BTreeMap<String, FragmentKey>, DataError> {
        if let Some(memory) = memory {
            use aft_store::heap::HeapBytes as _;
            let mut seen = aft_store::heap::Seen::new();
            memory.push((
                "write.content_builder".to_string(),
                self.content.heap_bytes(&mut seen),
            ));
            memory.push((
                "write.graph_builder".to_string(),
                match &mut self.graph {
                    GraphOutput::Buffered(graph) => graph.heap_bytes(&mut seen),
                    GraphOutput::Streamed(graph) => {
                        graph.get_mut().expect("graph spill lock").held_bytes()
                    }
                },
            ));
        }
        self.content.write(writer)?;
        match self.graph {
            GraphOutput::Buffered(graph) => graph.write(writer),
            GraphOutput::Streamed(graph) => {
                graph.into_inner().expect("graph spill lock").write(writer)
            }
        }
        .map_err(DataError::store)?;
        Ok(self.keys)
    }
}

/// Runs `run` with every fragment a publication on this thread writes built
/// again from its decoded resolution, whatever the refresh kept.
#[cfg(test)]
pub(super) fn with_fragments_built_again<T>(run: impl FnOnce() -> T) -> T {
    BUILD_AGAIN.with(|again| again.set(true));
    let result = run();
    BUILD_AGAIN.with(|again| again.set(false));
    result
}

/// How many fragments writers have built on this thread.
#[cfg(test)]
pub(super) fn fragments_built_for_test() -> usize {
    FRAGMENTS_BUILT.with(std::cell::Cell::get)
}

#[cfg(test)]
thread_local! {
    static BUILD_AGAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static FRAGMENTS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static LEGACY_FRAGMENTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The file whose fragment a test's build stores damaged.
    pub(crate) static DAMAGED_FRAGMENT: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// A parsed file of a checkout: its path, and the record and fragment its
/// slice is read from.
pub(crate) struct StoredFile {
    path: PathName,
    record: RecordKey,
    fragment: FragmentKey,
}

impl StoredFile {
    /// `None` when `path` is not UTF-8: the call graph names files as text.
    pub(crate) fn new(path: PathName, record: RecordKey, fragment: FragmentKey) -> Option<Self> {
        path.to_str()?;
        Some(Self {
            path,
            record,
            fragment,
        })
    }
}

/// Where one path's record and fragment are: each as the segment and the
/// ordinal in it. Worktrees that read the file from the same segments have
/// the same entry, so the segments are named by their ids: a segment's
/// position among those a checkout reads is different in each.
#[derive(Debug, PartialEq)]
struct Located {
    path: PathName,
    record_key: RecordKey,
    fragment_key: FragmentKey,
    record: (SegmentId, u32),
    fragment: (SegmentId, u32),
}

static LOCATED: BlockTable<Located> = BlockTable::new();

/// What the lists of stored files take, each shared part counted once. `None`
/// while another thread uses them.
pub(super) fn file_lists_memory() -> Option<BlocksMemory> {
    LOCATED.memory()
}

impl ListEntry for Located {
    fn path(&self) -> &[u8] {
        &self.path
    }

    fn differs_by(&self, state: &mut std::hash::DefaultHasher) {
        use std::hash::Hash as _;
        (self.fragment_key, self.record, self.fragment).hash(state);
    }
}

impl Located {
    fn name(&self) -> &str {
        self.path.to_str().expect("a stored file's path is text")
    }

    /// The key as a parse and a slice name it.
    fn record_key(&self) -> String {
        self.record_key.digest().to_string()
    }
}

/// A checkout's slices read from its segments.
///
/// The reader owns its segments, so a checkout's snapshot can keep it for
/// as long as the snapshot lives. A file's record and fragment can be in
/// different segments, and a later segment can hold a newer fragment of a
/// file; the checkout's state names which fragment is current, and lookups
/// skip every other one.
///
/// A read that fails (a checksum, a malformed record) is recorded in
/// [`StoredSlices::failures`] and the file is treated as absent, because the
/// slice source answers with options; callers fail on any recorded failure.
#[doc(hidden)]
pub struct StoredSlices {
    /// Failed reads append counted strings after publication, without an edit.
    memory_epoch: std::sync::OnceLock<Arc<std::sync::atomic::AtomicU64>>,
    segments: Vec<Arc<Segment>>,
    /// Every parsed file, sorted by path.
    files: SharedList<Located>,
    /// The positions in `files`, sorted by where the files' fragments are.
    by_fragment: Vec<u32>,
    /// What the process's shared cache of decoded files knows this set by
    /// ([`super::slice_cache`]), which bounds what all checkouts hold.
    token: super::slice_cache::SourceToken,
    failures: Mutex<Vec<String>>,
}

impl Drop for StoredSlices {
    fn drop(&mut self) {
        super::slice_cache::shared().forget(self.token);
    }
}

/// Finds `key` in the newest of `segments` that holds it: the segment's
/// position among them and the ordinal in it.
fn find_newest<T>(
    segments: &[Option<T>],
    find: impl Fn(&T) -> Result<Option<u32>, aft_store::segment::SegmentError>,
) -> Result<Option<(usize, u32)>, String> {
    for (index, segment) in segments.iter().enumerate().rev() {
        let Some(segment) = segment else {
            continue;
        };
        if let Some(ordinal) = find(segment).map_err(|error| error.to_string())? {
            return Ok(Some((index, ordinal)));
        }
    }
    Ok(None)
}

/// What [`StoredSlices::open_files_if_held`] found.
pub(crate) enum Held {
    /// Every file's record and fragment.
    All(StoredSlices),
    /// The first file whose record or fragment no segment holds, named.
    Missing(String),
}

impl StoredSlices {
    /// Opens the slices of `inputs`'s parsed files in `segments` (oldest
    /// first), each with the fragment `fragments` names for it.
    ///
    /// # Errors
    ///
    /// When a segment is malformed, or a parsed file has no record or
    /// fragment in any segment.
    #[doc(hidden)]
    pub fn open(
        segments: Vec<Arc<Segment>>,
        inputs: &CheckoutInputs,
        fragments: &BTreeMap<String, FragmentKey>,
    ) -> Result<Self, String> {
        let files = inputs
            .parses
            .iter()
            .map(|(file, (key, _))| {
                let fragment = fragments
                    .get(file)
                    .ok_or_else(|| format!("no fragment key for {file}"))?;
                StoredFile::new(file.as_str().into(), record_key_of(key)?, *fragment)
                    .ok_or_else(|| format!("{file} is not UTF-8"))
            })
            .collect::<Result<Vec<_>, String>>()?;
        Self::open_files(segments, files)
    }

    /// Opens the slices of `files`, sorted by path, in `segments` (oldest
    /// first).
    ///
    /// # Errors
    ///
    /// When a segment is malformed, or a file has no record or fragment in
    /// any segment.
    pub(crate) fn open_files(
        segments: Vec<Arc<Segment>>,
        files: Vec<StoredFile>,
    ) -> Result<Self, String> {
        match Self::open_files_if_held(segments, files)? {
            Held::All(slices) => Ok(slices),
            Held::Missing(what) => Err(what),
        }
    }

    /// [`Self::open_files`], telling apart a file whose record or fragment
    /// no segment holds ([`Held::Missing`]) from a segment that cannot be
    /// read (the error). The caller must validate a published state's graph
    /// producer before pairing its fragment keys with current record keys:
    /// shared segments can hold records from more than one extractor.
    ///
    /// # Errors
    ///
    /// When a segment is malformed.
    pub(crate) fn open_files_if_held(
        segments: Vec<Arc<Segment>>,
        files: Vec<StoredFile>,
    ) -> Result<Held, String> {
        debug_assert!(files.is_sorted_by(|a, b| a.path < b.path));
        let mut located = SharedList::builder(&LOCATED);
        let mut by_fragment = Vec::with_capacity(files.len());
        {
            let contents = segments
                .iter()
                .map(|segment| ContentSegment::open(segment))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?;
            let graphs = segments
                .iter()
                .map(|segment| GraphSegment::open(segment))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| error.to_string())?;
            for (position, file) in files.into_iter().enumerate() {
                let missing = |what: &str| {
                    let path = String::from_utf8_lossy(&file.path);
                    Held::Missing(format!("no stored {what} for {path}"))
                };
                let Some(record) = find_newest(&contents, |content| content.find(file.record))?
                else {
                    return Ok(missing("record"));
                };
                let Some(fragment) = find_newest(&graphs, |graph| graph.find(file.fragment))?
                else {
                    return Ok(missing("fragment"));
                };
                let position = u32::try_from(position).map_err(|_| "too many files".to_string())?;
                let at = |(index, ordinal): (usize, u32)| (segments[index].id(), ordinal);
                let (record, fragment) = (at(record), at(fragment));
                by_fragment.push((fragment, position));
                located.push(Located {
                    path: file.path,
                    record_key: file.record,
                    fragment_key: file.fragment,
                    record,
                    fragment,
                });
            }
        }
        by_fragment.sort_unstable();
        Ok(Held::All(Self {
            segments,
            files: located.finish(),
            by_fragment: by_fragment
                .into_iter()
                .map(|(_, position)| position)
                .collect(),
            token: super::slice_cache::SourceToken::next(),
            memory_epoch: std::sync::OnceLock::new(),
            failures: Mutex::new(Vec::new()),
        }))
    }

    /// The bytes of the lists with an entry per file, without the parts that
    /// other checkouts can share.
    #[cfg(test)]
    pub(super) fn list_bytes(&self) -> usize {
        use aft_store::heap::{HeapBytes as _, Seen};
        let mut seen = Seen::new().leaving_out_process_shared();
        self.files.heap_bytes(&mut seen) + self.by_fragment.heap_bytes(&mut seen)
    }

    #[cfg(test)]
    pub(super) fn names(&self) -> impl Iterator<Item = &PathName> {
        self.files.iter().map(|located| &located.path)
    }

    /// Reads that failed.
    pub(crate) fn failures(&self) -> Vec<String> {
        #[allow(unused_mut)]
        let mut failures = self
            .failures
            .lock()
            .expect("no panics while holding it")
            .clone();
        #[cfg(any(test, feature = "test-support"))]
        INJECTED_FAILURES.with(|injected| failures.extend(injected.borrow().iter().cloned()));
        failures
    }

    fn fail(&self, what: String) {
        self.failures
            .lock()
            .expect("no panics while holding it")
            .push(what);
        if let Some(epoch) = self.memory_epoch.get() {
            epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        }
    }

    pub(crate) fn track_memory(&self, epoch: Arc<std::sync::atomic::AtomicU64>) {
        let _ = self.memory_epoch.set(epoch);
    }

    fn located(&self, file: &str) -> Option<&Located> {
        self.files.find(file.as_bytes())
    }

    fn segment(&self, id: SegmentId) -> &Segment {
        // A checkout reads few segments.
        let segment = self.segments.iter().find(|segment| segment.id() == id);
        segment.expect("a listed file's segment is one of these")
    }

    fn content(&self, segment: SegmentId) -> Result<ContentSegment<'_>, String> {
        ContentSegment::open(self.segment(segment))
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "a record's segment has no content sections".to_string())
    }

    fn graph(&self, segment: SegmentId) -> Result<GraphSegment<'_>, String> {
        GraphSegment::open(self.segment(segment))
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "a fragment's segment has no graph sections".to_string())
    }

    fn load(&self, file: &str, located: &Located) -> Result<FileSlice, String> {
        let graph = self.graph(located.fragment.0)?;
        let record_key = located.record_key();
        // The slice stored with the fragment, when its segment has one.
        if let Some(bytes) = graph
            .slice(located.fragment.1)
            .map_err(|error| error.to_string())?
        {
            return FileSlice::decode(file, &record_key, &bytes).map_err(|error| error.to_string());
        }
        // Otherwise assembled from the content record and the fragment.
        let record = self
            .content(located.record.0)?
            .record(located.record.1)
            .map_err(|error| error.to_string())?;
        let CallgraphBlob::Parse(parse) =
            blob_from_record(&record).map_err(|error| error.to_string())?
        else {
            return Err(format!("{file}: its stored record is not a parse"));
        };
        let bytes = graph
            .fragment(located.fragment.1)
            .map_err(|error| error.to_string())?;
        let resolution = super::fragment::decode(&record_key, file, &bytes)
            .map_err(|error| error.0.to_string())?;
        Ok(FileSlice::build(file, &record_key, &parse, &resolution))
    }

    /// The configuration bytes of every path of `state` the resolver reads
    /// as configuration, from their stored records. A configuration file
    /// whose record no segment holds is left out, as a missing file is.
    ///
    /// # Errors
    ///
    /// When a record cannot be read.
    pub(crate) fn configs(
        &self,
        state: &aft_store::checkout::CheckoutState,
    ) -> Result<HashMap<Vec<u8>, Arc<[u8]>>, String> {
        let contents = self
            .segments
            .iter()
            .map(|segment| ContentSegment::open(segment))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        let mut configs = HashMap::new();
        for record in state.paths() {
            if !super::content::is_config_language(&record.language) {
                continue;
            }
            let key = super::content::record_key(record.content, &record.language);
            let Some((index, ordinal)) = find_newest(&contents, |content| content.find(key))?
            else {
                continue;
            };
            let stored = contents[index]
                .as_ref()
                .expect("found in it")
                .record(ordinal)
                .map_err(|error| error.to_string())?;
            if let aft_store::content::RecordBody::Config { source } = stored.data {
                configs.insert(record.path.to_vec(), Arc::from(source));
            }
        }
        Ok(configs)
    }

    /// Every file with a stored resolution, with its record key, in path
    /// order.
    pub(crate) fn parsed_files(&self) -> impl ExactSizeIterator<Item = (&str, RecordKey)> {
        self.files
            .iter()
            .map(|located| (located.name(), located.record_key))
    }

    /// The record key of `file`'s stored parse, read without decoding it.
    pub(crate) fn record_key_of(&self, file: &str) -> Option<RecordKey> {
        self.located(file).map(|located| located.record_key)
    }

    /// `file`'s record key and parse: the one another reader of the same
    /// record holds, or read and decoded now. A read that fails is recorded in
    /// [`Self::failures`].
    pub(crate) fn parse_of(
        &self,
        file: &str,
    ) -> Option<(String, Arc<crate::callgraph_store::join::ParseBlob>)> {
        let located = self.located(file)?;
        let shared = super::shared_files::parses();
        if let Some(parse) = shared.get(located.record_key) {
            return Some((located.record_key(), parse));
        }
        let read = || -> Result<_, String> {
            let record = self
                .content(located.record.0)?
                .record(located.record.1)
                .map_err(|error| error.to_string())?;
            match blob_from_record(&record).map_err(|error| error.to_string())? {
                CallgraphBlob::Parse(parse) => Ok(parse),
                CallgraphBlob::Config(_) => {
                    Err(format!("{file}: its stored record is not a parse"))
                }
            }
        };
        match read() {
            Ok(parse) => Some((
                located.record_key(),
                shared.keep(located.record_key, Arc::new(parse)),
            )),
            Err(error) => {
                self.fail(format!("parse of {file}: {error}"));
                None
            }
        }
    }

    /// Symbol rows for dead code without unpacking the file's body.
    pub(crate) fn call_symbols_of(&self, file: &str) -> Result<CallSymbols, String> {
        self.parse_projection(file, |content, ordinal| {
            let surface = content
                .surface(ordinal)
                .map_err(|error| error.to_string())?;
            ContentRecord::call_symbols_of(&surface)
                .map_err(|error| error.to_string())?
                .ok_or_else(|| format!("{file}: its stored record is not a parse"))
        })
    }

    /// A caller's reference rows, without decoding resolver facts.
    pub(crate) fn call_references_of(&self, file: &str) -> Result<Vec<BlobRef>, String> {
        self.parse_projection(file, |content, ordinal| {
            let body = content.body(ordinal).map_err(|error| error.to_string())?;
            ContentRecord::call_references_of(&body)
                .map_err(|error| error.to_string())?
                .into_iter()
                .map(|reference| blob_reference(reference).map_err(|error| error.to_string()))
                .collect()
        })
    }

    fn parse_projection<T>(
        &self,
        file: &str,
        read: impl FnOnce(ContentSegment<'_>, u32) -> Result<T, String>,
    ) -> Result<T, String> {
        let located = self
            .located(file)
            .ok_or_else(|| format!("no stored parse for {file}"))?;
        self.content(located.record.0)
            .and_then(|content| read(content, located.record.1))
            .inspect_err(|error| self.fail(format!("parse of {file}: {error}")))
    }

    /// `file`'s stored record key and fragment key: together they identify
    /// what the stored call graph says about the file.
    pub(crate) fn identity_of(&self, file: &str) -> Option<(RecordKey, FragmentKey)> {
        let located = self.located(file)?;
        Some((located.record_key, located.fragment_key))
    }

    /// A digest of `file`'s stored fragment bytes: equal digests mean the
    /// same resolution.
    ///
    /// # Errors
    ///
    /// When the fragment cannot be read.
    pub(crate) fn fragment_digest(&self, file: &str) -> Result<Option<String>, String> {
        let Some(located) = self.located(file) else {
            return Ok(None);
        };
        let bytes = self
            .graph(located.fragment.0)?
            .fragment(located.fragment.1)
            .map_err(|error| error.to_string())?;
        Ok(Some(blake3::hash(&bytes).to_hex().to_string()))
    }

    /// Whether `file` is a parsed file of the stored call graph.
    pub(crate) fn has_parsed_file(&self, file: &str) -> bool {
        self.located(file).is_some()
    }

    /// The dead-code facts `file`'s stored record holds, `None` when it
    /// holds none.
    ///
    /// # Errors
    ///
    /// When the file has no stored record or it cannot be read.
    pub(crate) fn dead_code_facts_of(&self, file: &str) -> Result<Option<Vec<u8>>, String> {
        let located = self
            .located(file)
            .ok_or_else(|| format!("no stored record for {file}"))?;
        let content = self.content(located.record.0)?;
        let error = |error: aft_store::segment::SegmentError| format!("record of {file}: {error}");
        let surface = content.surface(located.record.1).map_err(error)?;
        let body = content.body(located.record.1).map_err(error)?;
        ContentRecord::dead_code_facts_of(&surface, &body)
            .map(|facts| facts.map(<[u8]>::to_vec))
            .map_err(|error| format!("record of {file}: {error}"))
    }

    /// The method rows of `file`'s stored resolution, read without decoding
    /// the rest. A read that fails is recorded in [`Self::failures`].
    pub(crate) fn declared_of(
        &self,
        file: &str,
    ) -> Option<crate::callgraph_store::join::dispatch::declared::DeclaredMethods> {
        let located = self.located(file)?;
        self.graph(located.fragment.0)
            .and_then(|graph| {
                graph
                    .fragment(located.fragment.1)
                    .map_err(|error| error.to_string())
            })
            .and_then(|bytes| {
                super::fragment::decode_declared_methods(&bytes).map_err(|error| error.to_string())
            })
            .inspect_err(|error| self.fail(format!("resolution of {file}: {error}")))
            .ok()
    }

    /// `file`'s stored resolution, read and decoded now. A read that fails
    /// is recorded in [`Self::failures`].
    pub(crate) fn resolution_of(&self, file: &str) -> Option<FileResolution> {
        let located = self.located(file)?;
        let read = || -> Result<_, String> {
            let bytes = self
                .graph(located.fragment.0)?
                .fragment(located.fragment.1)
                .map_err(|error| error.to_string())?;
            super::fragment::decode(&located.record_key(), file, &bytes)
                .map_err(|error| error.0.to_string())
        };
        match read() {
            Ok(resolution) => Some(resolution),
            Err(error) => {
                self.fail(format!("resolution of {file}: {error}"));
                None
            }
        }
    }

    /// The files whose current fragment is listed under `term`, in every
    /// segment that has graph sections.
    /// The files whose stored resolution recorded `key` as an input of
    /// `kind`. Terms are stored as hashes, so a few files may be listed that
    /// did not record it; callers check the resolution itself.
    pub(crate) fn files_recording(&self, kind: TermKind, key: &[u8]) -> BTreeSet<String> {
        self.files_for(kind, key)
    }

    fn files_for(&self, kind: TermKind, term: &[u8]) -> BTreeSet<String> {
        let mut files = BTreeSet::new();
        for segment in &self.segments {
            let graph = match GraphSegment::open(segment) {
                Ok(Some(graph)) => graph,
                Ok(None) => continue,
                Err(error) => {
                    self.fail(format!("{kind:?} lookup: {error}"));
                    continue;
                }
            };
            match graph.candidates(kind, term) {
                Ok(ordinals) => files.extend(ordinals.into_iter().filter_map(|ordinal| {
                    let file = |position: u32| &self.files[position as usize];
                    let found = self
                        .by_fragment
                        .binary_search_by_key(&(segment.id(), ordinal), |position| {
                            file(*position).fragment
                        })
                        .ok()?;
                    Some(file(self.by_fragment[found]).name().to_string())
                })),
                Err(error) => self.fail(format!("{kind:?} lookup: {error}")),
            }
        }
        files
    }
}

/// The record key of a parse as the content plane stores it: the parse's
/// key is that record key's digest, spelled in hex.
fn record_key_of(key: &str) -> Result<RecordKey, String> {
    let mut bytes = [0u8; Digest128::LEN];
    if key.len() != 2 * Digest128::LEN {
        return Err(format!("record key {key} is not a digest"));
    }
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&key[2 * index..2 * index + 2], 16)
            .map_err(|_| format!("record key {key} is not a digest"))?;
    }
    Ok(RecordKey::from_digest(Digest128::from_bytes(bytes)))
}

impl SliceSource for StoredSlices {
    fn slice(&self, path: &str) -> Option<Arc<FileSlice>> {
        let located = self.located(path)?;
        let cache = super::slice_cache::shared();
        let fragment = Some(located.fragment_key);
        if let Some(slice) = cache.get(self.token, fragment, path) {
            return Some(slice);
        }
        match self.load(path, located) {
            Ok(slice) => Some(cache.insert(self.token, fragment, path, Arc::new(slice))),
            Err(error) => {
                self.fail(format!("{path}: {error}"));
                None
            }
        }
    }

    fn caller_files(&self, target_file: &str, target_symbol: &str) -> BTreeSet<String> {
        self.files_for(
            TermKind::CallTarget,
            &call_target(target_file, target_symbol),
        )
    }

    fn files_with_ref_name(&self, short_name: &str) -> BTreeSet<String> {
        self.files_for(TermKind::ReferenceName, short_name.as_bytes())
    }

    fn files_with_symbol_name(&self, name: &str) -> BTreeSet<String> {
        self.files_for(TermKind::SymbolName, name.as_bytes())
    }

    fn files_of_language(&self, language: &str) -> BTreeSet<String> {
        self.files_for(TermKind::Language, language.as_bytes())
    }

    fn files(&self) -> Vec<String> {
        self.files
            .iter()
            .map(|located| located.name().to_string())
            .collect()
    }
}

aft_store::heap_bytes_of_fields!(Located {
    path,
    record_key,
    fragment_key,
    record,
    fragment,
});
aft_store::heap_bytes_of_fields!(StoredSlices {
    memory_epoch,
    segments,
    files,
    by_fragment,
    token,
    failures,
});

#[cfg(test)]
mod memory_tests {
    use super::*;

    #[test]
    fn memory_figure_stored_read_failures_advance_the_epoch() {
        let Held::All(slices) = StoredSlices::open_files_if_held(Vec::new(), Vec::new()).unwrap()
        else {
            panic!("empty slices need no stored records");
        };
        let epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
        slices.track_memory(Arc::clone(&epoch));
        slices.fail("a stored record could not be decoded".into());
        assert_eq!(epoch.load(std::sync::atomic::Ordering::Acquire), 1);
        assert_eq!(slices.failures().len(), 1);
    }
}
