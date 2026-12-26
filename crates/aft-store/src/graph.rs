//! The call graph's per-file sections in a segment.
//!
//! | Section | Holds |
//! |---|---|
//! | fragment units | a unit table: each fragment key in ascending order; a fragment's ordinal is its position |
//! | fragment data, fragment index | each fragment's bytes, packed (see `packed`) |
//! | term lookup, one key space per [`TermKind`] | each term's 64-bit hash to its posting list |
//! | term postings, same key spaces | posting lists of fragment ordinals |
//! | slice data, slice index (optional) | each fragment's slice record, packed, by the fragment's ordinal |
//!
//! A fragment is one file's call-graph resolution, as bytes the caller
//! encodes; this plane does not interpret them. Terms let a query find the
//! fragments that can hold its answer (the callers of a target, the files
//! with a reference or symbol of some name, the files of a language)
//! without reading every fragment. Further terms name what each resolution
//! recorded as its inputs, so after an edit the files whose resolution may
//! have changed are found the same way. A term is stored as a hash, which
//! can collide, so a lookup returns candidates the caller confirms in the
//! fragment itself.
//!
//! A slice record is the file's call graph as queries read it, which the
//! caller derives from the fragment and the file's content record and
//! stores so a read does not have to derive it again. Its sections are
//! optional: a build that does not know them skips them, and a reader of a
//! segment without them derives the slice itself.

use std::collections::BTreeMap;
use std::sync::Arc;

mod scratch;
mod spill;
pub use scratch::Scratch;
pub use spill::{GraphSectionsSpill, PackedFragment};

use crate::ids::Digest128;
use crate::packed::{self, PackedBuilder, StoredUnit};
use crate::postings::{BLOCK_ENTRIES, PostingCursor, PostingLayout, PostingList, PostingsBuilder};
use crate::segment::{
    Alignment, ErrorKind, KeySpace, KnownSection, Requirement, SectionHandle, SectionId,
    SectionKind, SectionSpec, Segment, SegmentError, SegmentWriter,
};
use crate::table::{LookupTable, LookupTableBuilder, UnitLocation, UnitTable, UnitTableBuilder};

const UNITS: SectionKind = SectionKind::new(0x0300);
const DATA: SectionKind = SectionKind::new(0x0301);
const INDEX: SectionKind = SectionKind::new(0x0302);
const TERM_LOOKUP: SectionKind = SectionKind::new(0x0303);
const TERM_POSTINGS: SectionKind = SectionKind::new(0x0304);
/// Version 2 added the recorded-input terms; version 3 the method terms;
/// version 4 files folder reads under a folder's existence or its listing
/// separately. These sections are required, so raising this raises
/// [`crate::segment::FORMAT_VERSION`] too.
const VERSION: u16 = 4;
/// The graph sections' version, for a build that names what its saved
/// work depends on.
pub const SECTIONS_VERSION: u16 = VERSION;
const SLICE_DATA: SectionKind = SectionKind::new(0x0305);
const SLICE_INDEX: SectionKind = SectionKind::new(0x0306);
/// The version of the slice sections. They are optional, so raising it
/// needs no format bump: a reader that does not know a version skips the
/// sections and derives each slice instead.
const SLICE_VERSION: u16 = 1;
const UNIT_KEY_SPACE: KeySpace = KeySpace::new(0);

/// The graph sections this build reads.
pub const KNOWN: [KnownSection; 5] = [
    KnownSection {
        kind: UNITS,
        version: VERSION,
    },
    KnownSection {
        kind: DATA,
        version: VERSION,
    },
    KnownSection {
        kind: INDEX,
        version: VERSION,
    },
    KnownSection {
        kind: TERM_LOOKUP,
        version: VERSION,
    },
    KnownSection {
        kind: TERM_POSTINGS,
        version: VERSION,
    },
];

/// The optional graph sections this build reads: the slice records.
pub const KNOWN_OPTIONAL: [KnownSection; 2] = [
    KnownSection {
        kind: SLICE_DATA,
        version: SLICE_VERSION,
    },
    KnownSection {
        kind: SLICE_INDEX,
        version: SLICE_VERSION,
    },
];

/// Identifies one fragment: the caller derives it from everything the
/// fragment's bytes depend on being the same.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct FragmentKey(Digest128);

crate::heap_bytes_none!(FragmentKey);

impl FragmentKey {
    #[must_use]
    pub const fn from_digest(digest: Digest128) -> Self {
        Self(digest)
    }

    #[must_use]
    pub const fn digest(&self) -> Digest128 {
        self.0
    }
}

/// What a term names.
///
/// Do not add a kind for terms an update relies on. An older AFT sharing the
/// store can fold a checkout whose graph this build wrote (see
/// `write_folded`): it copies each fragment with the kinds it knows, so a
/// new kind's terms are lost, and a later fold by this build turns "never
/// filed" into "no fragment has it". File such terms under an existing kind
/// with a prefix of their own.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum TermKind {
    /// A call target: a file and a symbol in it.
    CallTarget,
    /// The short name of a reference.
    ReferenceName,
    /// A name a symbol can be looked up by.
    SymbolName,
    /// The language the file was parsed as.
    Language,
    /// An input key the file's binding recorded.
    BindingKey,
    /// An input key the file's resolution recorded.
    ResolutionKey,
    /// An input key the file's dispatch type targets recorded.
    DispatchKey,
    /// An input key the file's method-call sites recorded.
    SiteKey,
    /// A path or folder that a recorded checkout read of the file consulted.
    FactSubject,
    /// The name of a method the file declares.
    MethodName,
    /// The name of a method a Go interface of the file requires.
    GoRequired,
    /// The qualified name of a possible static receiver type.
    StaticType,
}

impl TermKind {
    const ALL: [Self; 12] = [
        Self::CallTarget,
        Self::ReferenceName,
        Self::SymbolName,
        Self::Language,
        Self::BindingKey,
        Self::ResolutionKey,
        Self::DispatchKey,
        Self::SiteKey,
        Self::FactSubject,
        Self::MethodName,
        Self::GoRequired,
        Self::StaticType,
    ];

    /// Whether every graph segment has this kind's sections. Segments written
    /// before sections for static receiver types were added can still be
    /// opened while their checkout rebuilds.
    const fn required(self) -> bool {
        !matches!(self, Self::StaticType)
    }

    const fn key_space(self) -> KeySpace {
        KeySpace::new(match self {
            Self::CallTarget => 1,
            Self::ReferenceName => 2,
            Self::SymbolName => 3,
            Self::Language => 4,
            Self::BindingKey => 5,
            Self::ResolutionKey => 6,
            Self::DispatchKey => 7,
            Self::SiteKey => 8,
            Self::FactSubject => 9,
            Self::MethodName => 10,
            Self::GoRequired => 11,
            Self::StaticType => 12,
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// The kinds folds on this thread leave out, as a build from before those
    /// kinds does.
    pub static KINDS_FOLDS_DO_NOT_KNOW: std::cell::RefCell<Vec<TermKind>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The stored hash of a term.
fn term_hash(term: &[u8]) -> u64 {
    let digest = Digest128::of(term);
    let bytes = digest.as_bytes();
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

fn layout() -> PostingLayout {
    PostingLayout::new(&[])
}

/// The fewest bytes one posting block takes in [`layout`], which has no
/// payload columns: the 12-byte block header alone (first and last ordinal,
/// entry count, delta width, a reserved byte), when every delta in the block
/// is zero bits wide. A block holds at most [`BLOCK_ENTRIES`] entries.
const MIN_POSTING_BLOCK_LEN: u64 = 12;

/// Whether the posting section, `section_len` bytes long, can hold `list`:
/// the blocks its count needs, each at least [`MIN_POSTING_BLOCK_LEN`]
/// bytes, must fit between its offset and the section's end.
fn fits(list: PostingList, section_len: u64) -> bool {
    let needed = u64::from(list.count).div_ceil(BLOCK_ENTRIES as u64) * MIN_POSTING_BLOCK_LEN;
    list.offset
        .checked_add(needed)
        .is_some_and(|end| end <= section_len)
}

/// A fragment's terms as the graph sections store them: hashed, each once, in
/// ascending order of kind and hash. A caller that builds fragments ahead of
/// the segment keeps these in place of the terms' text, which takes several
/// times the memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FragmentTerms {
    hashes: Box<[u64]>,
    /// Where each kind's hashes end, in the order of [`TermKind::ALL`].
    ends: [u32; TermKind::ALL.len()],
}

impl FragmentTerms {
    #[must_use]
    pub fn of<'t>(terms: impl IntoIterator<Item = (TermKind, &'t [u8])>) -> Self {
        let mut hashed = terms
            .into_iter()
            .map(|(kind, term)| (kind, term_hash(term)))
            .collect::<Vec<_>>();
        hashed.sort_unstable();
        hashed.dedup();
        let ends = TermKind::ALL.map(|kind| {
            u32::try_from(hashed.partition_point(|(of, _)| *of <= kind))
                .expect("a file has fewer than 2^32 terms")
        });
        Self {
            hashes: hashed.into_iter().map(|(_, hash)| hash).collect(),
            ends,
        }
    }

    fn iter(&self) -> impl Iterator<Item = (TermKind, u64)> + '_ {
        let mut start = 0;
        TermKind::ALL
            .into_iter()
            .zip(self.ends)
            .flat_map(move |(kind, end)| {
                let hashes = &self.hashes[start..end as usize];
                start = end as usize;
                hashes.iter().map(move |hash| (kind, *hash))
            })
    }
}

impl crate::heap::HeapBytes for FragmentTerms {
    fn heap_bytes(&self, seen: &mut crate::heap::Seen) -> usize {
        self.hashes.heap_bytes(seen)
    }
}

/// Bytes a [`GraphSectionsBuilder`] writes: its own, shared with a caller that
/// built them earlier and still reads them, or packed already.
enum UnitBytes {
    Owned(Vec<u8>),
    Shared(Arc<dyn AsRef<[u8]> + Send + Sync>),
    Packed(StoredUnit),
}

impl UnitBytes {
    fn pack(&mut self) {
        let packed = match self {
            Self::Owned(bytes) => StoredUnit::packed(bytes),
            Self::Shared(bytes) => StoredUnit::packed((**bytes).as_ref()),
            Self::Packed(_) => return,
        };
        *self = Self::Packed(packed);
    }

    fn push_to(&self, section: &mut PackedBuilder) {
        match self {
            Self::Owned(bytes) => section.push(bytes),
            Self::Shared(bytes) => section.push((**bytes).as_ref()),
            Self::Packed(unit) => section.push_stored(unit),
        }
    }

    /// Shared bytes count for the caller that built them.
    fn own_bytes(&self) -> usize {
        match self {
            Self::Owned(bytes) => bytes.capacity(),
            Self::Shared(_) => 0,
            Self::Packed(unit) => unit.parts().2.len(),
        }
    }
}

impl std::fmt::Debug for UnitBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owned(bytes) => f.debug_tuple("Owned").field(&bytes.len()).finish(),
            Self::Shared(bytes) => {
                let len = (**bytes).as_ref().len();
                f.debug_tuple("Shared").field(&len).finish()
            }
            Self::Packed(unit) => f.debug_tuple("Packed").field(unit).finish(),
        }
    }
}

#[derive(Debug)]
struct PendingFragment {
    bytes: UnitBytes,
    /// The fragment's slice record, empty for none.
    slice: UnitBytes,
    terms: Arc<FragmentTerms>,
}

/// Collects fragments for the graph sections of one segment.
#[derive(Debug, Default)]
pub struct GraphSectionsBuilder {
    fragments: BTreeMap<FragmentKey, PendingFragment>,
}

impl crate::heap::HeapBytes for GraphSectionsBuilder {
    fn heap_bytes(&self, seen: &mut crate::heap::Seen) -> usize {
        let entry = std::mem::size_of::<FragmentKey>() + std::mem::size_of::<PendingFragment>();
        crate::heap::btree_bytes(self.fragments.len(), entry)
            + self
                .fragments
                .values()
                .map(|pending| {
                    pending.bytes.own_bytes()
                        + pending.slice.own_bytes()
                        + pending.terms.heap_bytes(seen)
                })
                .sum::<usize>()
    }
}

impl GraphSectionsBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a fragment with the terms it answers for. Adding a key twice
    /// keeps the first.
    pub fn add<'t>(
        &mut self,
        key: FragmentKey,
        bytes: Vec<u8>,
        terms: impl IntoIterator<Item = (TermKind, &'t [u8])>,
    ) {
        self.add_with_slice(key, bytes, Vec::new(), terms);
    }

    /// [`Self::add`], with the fragment's slice record, which a reader gets
    /// back from [`GraphSegment::slice`]. An empty record is none.
    pub fn add_with_slice<'t>(
        &mut self,
        key: FragmentKey,
        bytes: Vec<u8>,
        slice: Vec<u8>,
        terms: impl IntoIterator<Item = (TermKind, &'t [u8])>,
    ) {
        self.fragments
            .entry(key)
            .or_insert_with(|| PendingFragment {
                bytes: UnitBytes::Owned(bytes),
                slice: UnitBytes::Owned(slice),
                terms: Arc::new(FragmentTerms::of(terms)),
            });
    }

    /// [`Self::add_with_slice`] for a fragment the caller built earlier. Its
    /// bytes and terms are shared with the caller, not copied.
    pub fn add_shared(
        &mut self,
        key: FragmentKey,
        bytes: Arc<dyn AsRef<[u8]> + Send + Sync>,
        slice: Arc<dyn AsRef<[u8]> + Send + Sync>,
        terms: Arc<FragmentTerms>,
    ) {
        self.fragments
            .entry(key)
            .or_insert_with(|| PendingFragment {
                bytes: UnitBytes::Shared(bytes),
                slice: UnitBytes::Shared(slice),
                terms,
            });
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.fragments.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fragments.is_empty()
    }

    /// Keeps only the fragments `keep` accepts: a build leaves out those
    /// another segment of the family already holds.
    pub fn retain(&mut self, mut keep: impl FnMut(FragmentKey) -> bool) {
        self.fragments.retain(|key, _| keep(*key));
    }

    /// Packs the fragments `wanted` accepts as [`Self::write`] stores them, so
    /// a caller can do that work before it takes the store's writer.
    pub fn pack(&mut self, mut wanted: impl FnMut(FragmentKey) -> bool) {
        for (key, pending) in &mut self.fragments {
            if wanted(*key) {
                pending.bytes.pack();
                pending.slice.pack();
            }
        }
    }

    /// Writes the graph sections into `writer`.
    ///
    /// # Errors
    ///
    /// When a write fails.
    pub fn write(self, writer: &mut SegmentWriter) -> Result<(), SegmentError> {
        let mut table = UnitTableBuilder::new(Digest128::LEN);
        let mut data = PackedBuilder::with_capacity(self.fragments.len());
        let mut slices = PackedBuilder::with_capacity(self.fragments.len());
        let mut lists = BTreeMap::<(TermKind, u64), Vec<u32>>::new();
        for (key, pending) in self.fragments {
            // A fragment's bytes are found through the packed index by
            // ordinal, so the unit table carries no location.
            let ordinal = table.push(key.0.as_bytes(), UnitLocation { offset: 0, len: 0 });
            pending.bytes.push_to(&mut data);
            pending.slice.push_to(&mut slices);
            for term in pending.terms.iter() {
                lists.entry(term).or_default().push(ordinal);
            }
        }
        let (table, units) = table.finish();
        writer.write_section(spec(UNITS, UNIT_KEY_SPACE), &table, units)?;
        let (data, index) = data.finish();
        writer.write_section(spec(DATA, UNIT_KEY_SPACE), &data, units)?;
        writer.write_section(spec(INDEX, UNIT_KEY_SPACE), &index, units)?;
        let (slices, slice_index) = slices.finish();
        writer.write_section(slice_spec(SLICE_DATA), &slices, units)?;
        writer.write_section(slice_spec(SLICE_INDEX), &slice_index, units)?;
        for kind in TermKind::ALL {
            let mut postings = PostingsBuilder::new(layout());
            let mut lookup = LookupTableBuilder::new();
            for ((_, hash), ordinals) in lists.range((kind, 0)..=(kind, u64::MAX)) {
                lookup.push(*hash, postings.add_list(ordinals, &[]));
            }
            let (lookup, terms) = lookup.finish();
            writer.write_section(spec(TERM_LOOKUP, kind.key_space()), &lookup, terms)?;
            let (postings, entries) = postings.finish();
            writer.write_section(spec(TERM_POSTINGS, kind.key_space()), &postings, entries)?;
        }
        Ok(())
    }
}

fn spec(kind: SectionKind, key_space: KeySpace) -> SectionSpec {
    SectionSpec {
        id: SectionId::new(kind, key_space),
        version: VERSION,
        alignment: Alignment::Word,
        requirement: Requirement::Required,
    }
}

fn slice_spec(kind: SectionKind) -> SectionSpec {
    SectionSpec {
        id: SectionId::new(kind, UNIT_KEY_SPACE),
        version: SLICE_VERSION,
        alignment: Alignment::Word,
        requirement: Requirement::Optional,
    }
}

/// Writes into `writer` the graph sections of a segment holding `units`,
/// each `(key, source, ordinal)` the fragment at `ordinal` of the source
/// segment at `source`, copied as stored with its slice record and its
/// terms: the sections a [`GraphSectionsBuilder`] holding the same
/// fragments writes (see `crate::fold`). A fragment whose source has no
/// slice sections gets an empty slice record, which readers treat as none.
/// `units` must be in strictly ascending key order.
///
/// # Errors
///
/// When a read or a write fails, or a source's sections are malformed.
///
/// # Panics
///
/// When `units` is not in strictly ascending key order, names a source
/// that is not in `sources`, or an ordinal past its source's units.
pub fn write_folded(
    writer: &mut SegmentWriter,
    sources: &[GraphSegment<'_>],
    units: &[(FragmentKey, usize, u32)],
) -> Result<(), SegmentError> {
    let mut renumbered = sources
        .iter()
        .map(|source| vec![crate::fold::NOT_COPIED; source.len() as usize])
        .collect::<Vec<_>>();
    let mut table = UnitTableBuilder::new(Digest128::LEN);
    for (key, source, ordinal) in units {
        // A fragment's bytes are found through the packed index by
        // ordinal, so the unit table carries no location.
        let new = table.push(key.0.as_bytes(), UnitLocation { offset: 0, len: 0 });
        renumbered[*source][*ordinal as usize] = new;
    }
    let (table, count) = table.finish();
    writer.begin_section(spec(DATA, UNIT_KEY_SPACE))?;
    let mut data = packed::PackedCopy::with_capacity(units.len());
    for (_, source, ordinal) in units {
        let source = &sources[*source];
        data.push(
            writer,
            &packed::read_stored(source.segment, source.data, source.index, *ordinal)?,
        )?;
    }
    writer.end_section(count)?;
    writer.write_section(spec(INDEX, UNIT_KEY_SPACE), &data.finish(), count)?;
    writer.begin_section(slice_spec(SLICE_DATA))?;
    let mut slices = packed::PackedCopy::with_capacity(units.len());
    for (_, source, ordinal) in units {
        let source = &sources[*source];
        let slice = match source.slices {
            Some((data, index)) => packed::read_stored(source.segment, data, index, *ordinal)?,
            None => packed::StoredUnit::EMPTY,
        };
        slices.push(writer, &slice)?;
    }
    writer.end_section(count)?;
    writer.write_section(slice_spec(SLICE_INDEX), &slices.finish(), count)?;
    writer.write_section(spec(UNITS, UNIT_KEY_SPACE), &table, count)?;
    for kind in TermKind::ALL {
        #[cfg(any(test, feature = "test-support"))]
        if KINDS_FOLDS_DO_NOT_KNOW.with(|kinds| kinds.borrow().contains(&kind)) {
            continue;
        }
        let postings = sources
            .iter()
            .zip(&renumbered)
            .filter_map(|(source, renumbered)| {
                let (_, lookup, postings) = source.terms.iter().find(|(each, ..)| *each == kind)?;
                Some(crate::fold::PostingSource {
                    segment: source.segment,
                    lookup: LookupTable::reopen(source.segment, lookup.section()),
                    postings: *postings,
                    renumbered,
                })
            })
            .collect::<Vec<_>>();
        crate::fold::write_postings(
            writer,
            spec(TERM_POSTINGS, kind.key_space()),
            spec(TERM_LOOKUP, kind.key_space()),
            &layout(),
            &postings,
        )?;
    }
    Ok(())
}

/// The graph sections of one open segment.
#[derive(Debug)]
pub struct GraphSegment<'s> {
    segment: &'s Segment,
    units: UnitTable<'s>,
    data: SectionHandle,
    index: SectionHandle,
    /// The slice data and index sections, when the segment has them.
    slices: Option<(SectionHandle, SectionHandle)>,
    terms: Vec<(TermKind, LookupTable<'s>, SectionHandle)>,
}

impl<'s> GraphSegment<'s> {
    /// The segment's graph sections, or `None` when it has none.
    ///
    /// # Errors
    ///
    /// When the segment has only some of them, or they are malformed.
    pub fn open(segment: &'s Segment) -> Result<Option<Self>, SegmentError> {
        Self::open_kinds(segment, &TermKind::ALL)
    }

    /// [`Self::open`], for the term kinds `kinds`, in any order.
    fn open_kinds(segment: &'s Segment, kinds: &[TermKind]) -> Result<Option<Self>, SegmentError> {
        let required = || kinds.iter().copied().filter(|kind| kind.required());
        let section = |kind, key_space| segment.section(SectionId::new(kind, key_space));
        let mut handles = vec![
            section(UNITS, UNIT_KEY_SPACE),
            section(DATA, UNIT_KEY_SPACE),
            section(INDEX, UNIT_KEY_SPACE),
        ];
        for kind in required() {
            handles.push(section(TERM_LOOKUP, kind.key_space()));
            handles.push(section(TERM_POSTINGS, kind.key_space()));
        }
        let static_space = TermKind::StaticType.key_space();
        let static_pair = (
            section(TERM_LOOKUP, static_space),
            section(TERM_POSTINGS, static_space),
        );
        if handles.iter().all(Option::is_none) && static_pair == (None, None) {
            return Ok(None);
        }
        let Some(handles) = handles.into_iter().collect::<Option<Vec<_>>>() else {
            return Err(malformed(segment, "a segment has only some graph sections"));
        };
        let units = UnitTable::open(segment, handles[0])?;
        if segment.info(handles[2]).len != u64::from(units.len()) * packed::INDEX_ENTRY_LEN as u64 {
            return Err(malformed(
                segment,
                "the fragment index does not match the unit table",
            ));
        }
        let mut terms = Vec::with_capacity(kinds.len());
        // The handles were collected in this very order.
        let (pairs, _) = handles[3..].as_chunks::<2>();
        for (kind, [lookup, postings]) in required().zip(pairs) {
            terms.push((kind, LookupTable::open(segment, *lookup)?, *postings));
        }
        match static_pair {
            (Some(lookup), Some(postings)) => terms.push((
                TermKind::StaticType,
                LookupTable::open(segment, lookup)?,
                postings,
            )),
            // Existing graph segments can still be opened while the checkout rebuilds.
            (None, None) => {}
            _ => {
                return Err(malformed(
                    segment,
                    "a segment has only one static type section",
                ));
            }
        }
        let slices = match (
            section(SLICE_DATA, UNIT_KEY_SPACE),
            section(SLICE_INDEX, UNIT_KEY_SPACE),
        ) {
            (None, None) => None,
            (Some(data), Some(index)) => {
                if segment.info(index).len
                    != u64::from(units.len()) * packed::INDEX_ENTRY_LEN as u64
                {
                    return Err(malformed(
                        segment,
                        "the slice index does not match the unit table",
                    ));
                }
                Some((data, index))
            }
            _ => {
                return Err(malformed(
                    segment,
                    "a segment has only one of the slice sections",
                ));
            }
        };
        Ok(Some(Self {
            segment,
            units,
            data: handles[1],
            index: handles[2],
            slices,
            terms,
        }))
    }

    /// How many fragments the segment holds.
    #[must_use]
    pub fn len(&self) -> u32 {
        self.units.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// The ordinal of the fragment with `key`.
    ///
    /// # Errors
    ///
    /// When a read fails.
    pub fn find(&self, key: FragmentKey) -> Result<Option<u32>, SegmentError> {
        Ok(self
            .units
            .get(key.0.as_bytes())?
            .map(|(ordinal, _)| ordinal))
    }

    /// The fragment key at `ordinal`.
    ///
    /// # Errors
    ///
    /// When a read fails.
    pub fn key(&self, ordinal: u32) -> Result<FragmentKey, SegmentError> {
        let (key, _) = self.units.entry(ordinal)?;
        let bytes = <[u8; Digest128::LEN]>::try_from(key.as_slice())
            .map_err(|_| malformed(self.segment, "a fragment key has the wrong width"))?;
        Ok(FragmentKey(Digest128::from_bytes(bytes)))
    }

    /// The bytes of the fragment at `ordinal`.
    ///
    /// # Errors
    ///
    /// When a read fails, a block fails its checksum, or the bytes do not
    /// unpack.
    pub fn fragment(&self, ordinal: u32) -> Result<Vec<u8>, SegmentError> {
        packed::read(self.segment, self.data, self.index, ordinal)
    }

    /// The slice record stored with the fragment at `ordinal`, or `None`
    /// when the segment has no slice sections or none was stored for it.
    ///
    /// # Errors
    ///
    /// As [`Self::fragment`].
    pub fn slice(&self, ordinal: u32) -> Result<Option<Vec<u8>>, SegmentError> {
        let Some((data, index)) = self.slices else {
            return Ok(None);
        };
        let bytes = packed::read(self.segment, data, index, ordinal)?;
        Ok((!bytes.is_empty()).then_some(bytes))
    }

    /// The ordinals of the fragments added with `term` of `kind`, ascending.
    /// May include fragments whose term only shares its hash.
    ///
    /// # Errors
    ///
    /// When a read fails, a posting block is malformed, or the segment lacks
    /// the sections of a kind every graph segment has: an empty answer would
    /// say that no fragment has the term.
    pub fn candidates(&self, kind: TermKind, term: &[u8]) -> Result<Vec<u32>, SegmentError> {
        let Some((_, lookup, postings)) = self.terms.iter().find(|(each, ..)| *each == kind) else {
            if kind.required() {
                return Err(malformed(
                    self.segment,
                    "a graph segment has no sections for a required term kind",
                ));
            }
            return Ok(Vec::new());
        };
        let Some(list) = lookup.get(term_hash(term))? else {
            return Ok(Vec::new());
        };
        // The count is stored, so it is checked against the bytes its blocks
        // would occupy before room is reserved for that many ordinals.
        if !fits(list, self.segment.info(*postings).len) {
            return Err(malformed(
                self.segment,
                "a term's posting count needs more bytes than its section holds",
            ));
        }
        let mut cursor = PostingCursor::new(self.segment, *postings, layout(), list);
        let mut ordinals = Vec::with_capacity(list.count as usize);
        while let Some(block) = cursor.next_block()? {
            ordinals.extend_from_slice(&block.ordinals);
        }
        Ok(ordinals)
    }
}

fn malformed(segment: &Segment, reason: &'static str) -> SegmentError {
    SegmentError::new(segment.path(), ErrorKind::Malformed(reason))
}

crate::heap_bytes_none!(TermKind);

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::cache::BlockCache;
    use crate::ids::{FamilyId, SegmentId, WriterIncarnation};
    use crate::segment::{BLOCK_LEN, SegmentMeta};

    fn key(n: u8) -> FragmentKey {
        FragmentKey(Digest128::of(&[n]))
    }

    fn family() -> FamilyId {
        FamilyId::from_digest(Digest128::of(b"repo"))
    }

    fn create(path: &Path) -> SegmentWriter {
        SegmentWriter::create(
            path,
            SegmentMeta {
                family: family(),
                segment: SegmentId::new(1),
                incarnation: WriterIncarnation::new(1),
                created_unix_ms: 0,
            },
        )
        .unwrap()
    }

    fn open(path: &Path) -> Segment {
        let known = KNOWN
            .iter()
            .chain(&KNOWN_OPTIONAL)
            .copied()
            .collect::<Vec<_>>();
        Segment::open(
            path,
            family(),
            &known,
            Arc::new(BlockCache::new(16 * BLOCK_LEN)),
        )
        .unwrap()
    }

    fn write(path: &Path, builder: Option<GraphSectionsBuilder>) -> Segment {
        let mut writer = create(path);
        if let Some(builder) = builder {
            builder.write(&mut writer).unwrap();
        }
        writer.finish().unwrap();
        open(path)
    }

    #[test]
    fn streamed_sections_equal_buffered_with_ordering_and_leave_out() {
        use crate::family::Family;
        use crate::spill::{Config, WriteGuard};
        let dir = tempfile::tempdir().unwrap();
        let store = Family::open(&dir.path().join("store"), family()).unwrap();
        let workspace = scratch::for_test(&store.dir().join("builds"));
        let scratch = workspace.path().to_path_buf();
        let mut config = Config::new(128 * 1024);
        config.buffer_bytes = 1024;
        config.fan_in = 2;
        let mut streamed =
            GraphSectionsSpill::new(workspace, config, WriteGuard::new(|| Ok(()))).unwrap();
        let mut buffered = GraphSectionsBuilder::new();
        // The same fragments shared by their caller, most of them packed
        // before the write.
        let mut shared = GraphSectionsBuilder::new();
        for n in (0..100u8).rev() {
            let bytes = vec![n; 16000 + usize::from(n)];
            let slice = if n % 2 == 0 { vec![n; 1000] } else { vec![] };
            let terms = TermKind::ALL
                .into_iter()
                .flat_map(|kind| {
                    [
                        (kind, b"shared".as_slice()),
                        (kind, bytes.as_slice()),
                        (kind, bytes.as_slice()),
                    ]
                })
                .collect::<Vec<_>>();
            streamed
                .add(
                    key(n),
                    PackedFragment::new(&bytes, &slice, terms.iter().copied()),
                )
                .unwrap();
            buffered.add_with_slice(key(n), bytes.clone(), slice.clone(), terms.iter().copied());
            shared.add_shared(
                key(n),
                Arc::new(bytes.clone()),
                Arc::new(slice.clone()),
                Arc::new(FragmentTerms::of(terms.iter().copied())),
            );
            // Duplicate pushes must keep the original bytes and term set.
            streamed
                .add(
                    key(n),
                    PackedFragment::new(
                        b"wrong",
                        b"wrong",
                        [(TermKind::CallTarget, b"wrong".as_slice())],
                    ),
                )
                .unwrap();
        }
        streamed.retain(|fragment| fragment != key(19));
        buffered.retain(|fragment| fragment != key(19));
        shared.pack(|fragment| fragment != key(7));
        shared.retain(|fragment| fragment != key(19));
        write(&dir.path().join("shared"), Some(shared));
        let expected = write(&dir.path().join("buffered"), Some(buffered));
        assert_eq!(
            std::fs::read(dir.path().join("buffered")).unwrap(),
            std::fs::read(dir.path().join("shared")).unwrap(),
        );
        let path = dir.path().join("streamed");
        let mut writer = create(&path);
        streamed.write(&mut writer).unwrap();
        writer.finish().unwrap();
        assert!(
            scratch.exists(),
            "the spill leaves its folder to the build workspace, which is deleted after publication"
        );
        assert_eq!(
            std::fs::read(dir.path().join("buffered")).unwrap(),
            std::fs::read(&path).unwrap(),
            "identical metadata produces byte-identical segments"
        );
        let actual = open(&path);
        actual.verify().unwrap();
        assert_eq!(expected.sections().count(), actual.sections().count());
        for (section, info) in expected.sections() {
            let other = actual.section(info.id).unwrap();
            assert_eq!(info.item_count, actual.info(other).item_count);
            assert_eq!(
                expected.read_range(section, 0..info.len).unwrap(),
                actual.read_range(other, 0..info.len).unwrap(),
                "section {:?}",
                info.id
            );
        }
        let graph = GraphSegment::open(&actual).unwrap().unwrap();
        assert!(graph.find(key(19)).unwrap().is_none());
        assert!(
            graph
                .candidates(TermKind::CallTarget, b"wrong")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn streamed_output_leaves_cleanup_to_its_owner_on_disk_full() {
        use crate::family::Family;
        use crate::spill::{Config, WriteGuard};
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let store = Family::open(&dir.path().join("store"), family()).unwrap();
        let workspace = scratch::for_test(&store.dir().join("builds"));
        let scratch = workspace.path().to_path_buf();
        let low = Arc::new(AtomicBool::new(false));
        let check = low.clone();
        let guard = WriteGuard::new(move || {
            if check.load(Ordering::Relaxed) {
                Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
            } else {
                Ok(())
            }
        });
        let mut spill = GraphSectionsSpill::new(workspace, Config::new(1 << 20), guard).unwrap();
        low.store(true, Ordering::Relaxed);
        let error = spill
            .add(key(1), PackedFragment::new(b"data", b"slice", []))
            .unwrap_err();
        assert!(
            matches!(error, crate::spill::Error::Io(error) if error.kind() == std::io::ErrorKind::StorageFull)
        );
        assert!(
            !scratch.join("fragments-00000000000000000000.bin").exists(),
            "a refused append must not create a fragment range"
        );
        drop(spill);
        assert!(
            scratch.exists(),
            "the workspace's owner is responsible for deleting scratch files"
        );
    }

    /// Graph sections holding one fragment and one call-target term, `t`,
    /// whose lookup entry says `list` while its postings hold one block with
    /// one ordinal. The segment's checksums are valid: only a writer could
    /// have stored such a list.
    fn write_forged(path: &Path, list: PostingList) -> Segment {
        let mut writer = create(path);
        let mut table = UnitTableBuilder::new(Digest128::LEN);
        table.push(key(1).0.as_bytes(), UnitLocation { offset: 0, len: 0 });
        let (table, units) = table.finish();
        writer
            .write_section(spec(UNITS, UNIT_KEY_SPACE), &table, units)
            .unwrap();
        let mut data = PackedBuilder::with_capacity(1);
        data.push(b"one");
        let (data, index) = data.finish();
        writer
            .write_section(spec(DATA, UNIT_KEY_SPACE), &data, units)
            .unwrap();
        writer
            .write_section(spec(INDEX, UNIT_KEY_SPACE), &index, units)
            .unwrap();
        for kind in TermKind::ALL {
            let mut postings = PostingsBuilder::new(layout());
            let mut lookup = LookupTableBuilder::new();
            if kind == TermKind::CallTarget {
                postings.add_list(&[0], &[]);
                lookup.push(term_hash(b"t"), list);
            }
            let (lookup, terms) = lookup.finish();
            writer
                .write_section(spec(TERM_LOOKUP, kind.key_space()), &lookup, terms)
                .unwrap();
            let (postings, entries) = postings.finish();
            writer
                .write_section(spec(TERM_POSTINGS, kind.key_space()), &postings, entries)
                .unwrap();
        }
        writer.finish().unwrap();
        open(path)
    }

    #[test]
    fn fragments_and_terms_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = GraphSectionsBuilder::new();
        let repeated = b"abcabcabc".repeat(100);
        builder.add(
            key(1),
            repeated.clone(),
            [
                (TermKind::CallTarget, b"lib.rs\0run".as_slice()),
                (TermKind::Language, b"rust".as_slice()),
            ],
        );
        builder.add_with_slice(
            key(2),
            b"two".to_vec(),
            b"slice of two".to_vec(),
            [
                (TermKind::CallTarget, b"lib.rs\0run".as_slice()),
                (TermKind::ReferenceName, b"run".as_slice()),
                (TermKind::Language, b"rust".as_slice()),
            ],
        );
        builder.add(key(3), Vec::new(), []);
        let path = dir.path().join("graph.seg");
        let segment = write(&path, Some(builder));
        let graph = GraphSegment::open(&segment).unwrap().unwrap();
        assert_eq!(graph.len(), 3);
        let one = graph.find(key(1)).unwrap().unwrap();
        let two = graph.find(key(2)).unwrap().unwrap();
        let three = graph.find(key(3)).unwrap().unwrap();
        assert_eq!(graph.key(one).unwrap(), key(1));
        assert_eq!(graph.fragment(one).unwrap(), repeated);
        assert_eq!(graph.fragment(two).unwrap(), b"two");
        assert!(graph.fragment(three).unwrap().is_empty());
        // A slice record comes back with its fragment; a fragment added
        // without one has none.
        assert_eq!(
            graph.slice(two).unwrap().as_deref(),
            Some(&b"slice of two"[..])
        );
        assert_eq!(graph.slice(one).unwrap(), None);
        assert_eq!(graph.slice(three).unwrap(), None);
        // A build that does not know the slice sections skips them, as they
        // are optional, and reads the rest.
        let older = Segment::open(
            &path,
            family(),
            &KNOWN,
            Arc::new(BlockCache::new(16 * BLOCK_LEN)),
        )
        .unwrap();
        let older = GraphSegment::open(&older).unwrap().unwrap();
        assert_eq!(older.fragment(two).unwrap(), b"two");
        assert_eq!(older.slice(two).unwrap(), None);
        let mut both = vec![one, two];
        both.sort_unstable();
        assert_eq!(
            graph
                .candidates(TermKind::CallTarget, b"lib.rs\0run")
                .unwrap(),
            both
        );
        assert_eq!(graph.candidates(TermKind::Language, b"rust").unwrap(), both);
        assert_eq!(
            graph.candidates(TermKind::ReferenceName, b"run").unwrap(),
            vec![two]
        );
        // The same term under another kind is a different term.
        assert!(
            graph
                .candidates(TermKind::SymbolName, b"run")
                .unwrap()
                .is_empty()
        );
        assert!(
            graph
                .candidates(TermKind::CallTarget, b"lib.rs\0other")
                .unwrap()
                .is_empty()
        );
    }

    /// Term kinds are paired with their sections by position. A required
    /// kind listed after the optional static types must still find its own.
    #[test]
    fn a_kind_after_the_optional_one_reads_its_own_sections() {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = GraphSectionsBuilder::new();
        builder.add(
            key(1),
            b"one".to_vec(),
            [
                (TermKind::MethodName, b"get".as_slice()),
                (TermKind::StaticType, b"pkg.Type".as_slice()),
            ],
        );
        let segment = write(&dir.path().join("graph"), Some(builder));
        let mut kinds = TermKind::ALL.to_vec();
        kinds.retain(|kind| *kind != TermKind::MethodName);
        kinds.push(TermKind::MethodName);
        assert!(
            kinds.iter().position(|kind| *kind == TermKind::StaticType) < Some(kinds.len() - 1)
        );
        let graph = GraphSegment::open_kinds(&segment, &kinds).unwrap().unwrap();
        assert_eq!(graph.candidates(TermKind::MethodName, b"get").unwrap(), [0]);
        assert_eq!(
            graph.candidates(TermKind::StaticType, b"pkg.Type").unwrap(),
            [0]
        );
        assert!(
            graph
                .candidates(TermKind::StaticType, b"get")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_missing_required_kind_is_an_error_and_a_missing_optional_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = GraphSectionsBuilder::new();
        builder.add(
            key(1),
            b"one".to_vec(),
            [(TermKind::MethodName, b"get".as_slice())],
        );
        let segment = write(&dir.path().join("graph"), Some(builder));
        let mut graph = GraphSegment::open(&segment).unwrap().unwrap();
        graph
            .terms
            .retain(|(kind, ..)| ![TermKind::MethodName, TermKind::StaticType].contains(kind));
        assert!(graph.candidates(TermKind::MethodName, b"get").is_err());
        assert!(
            graph
                .candidates(TermKind::StaticType, b"pkg.Type")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_segment_without_graph_sections_has_no_graph() {
        let dir = tempfile::tempdir().unwrap();
        let segment = write(&dir.path().join("empty.seg"), None);
        assert!(GraphSegment::open(&segment).unwrap().is_none());
    }

    #[test]
    fn a_posting_count_its_section_cannot_hold_is_refused_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        // The honest list: the forged segment is otherwise well formed.
        let segment = write_forged(
            &dir.path().join("honest.seg"),
            PostingList {
                offset: 0,
                count: 1,
            },
        );
        let graph = GraphSegment::open(&segment).unwrap().unwrap();
        assert_eq!(graph.candidates(TermKind::CallTarget, b"t").unwrap(), [0]);
        // An older writer stored no slice sections: no fragment has a slice.
        assert_eq!(graph.slice(0).unwrap(), None);
        for (name, list) in [
            // 2^32 - 1 ordinals, 16 GiB, from a 12-byte section.
            (
                "huge",
                PostingList {
                    offset: 0,
                    count: u32::MAX,
                },
            ),
            // One entry more than a block holds needs a second block.
            (
                "two blocks",
                PostingList {
                    offset: 0,
                    count: u32::try_from(BLOCK_ENTRIES).unwrap() + 1,
                },
            ),
            // An offset whose end does not fit in 64 bits.
            (
                "overflow",
                PostingList {
                    offset: u64::MAX - 4,
                    count: 1,
                },
            ),
        ] {
            let segment = write_forged(&dir.path().join(format!("{name}.seg")), list);
            let graph = GraphSegment::open(&segment).unwrap().unwrap();
            let error = graph.candidates(TermKind::CallTarget, b"t").unwrap_err();
            assert!(
                matches!(
                    error.kind(),
                    ErrorKind::Malformed(
                        "a term's posting count needs more bytes than its section holds"
                    )
                ),
                "{name}: {error}"
            );
            assert!(error.is_corruption(), "{name}");
        }
    }

    #[test]
    fn the_smallest_block_is_the_bound_the_count_check_assumes() {
        // A full block of equal ordinals has zero-width deltas: the shortest
        // block the layout can store. If the format ever stored less, the
        // count check would refuse real lists.
        let mut postings = PostingsBuilder::new(layout());
        let list = postings.add_list(&[7; BLOCK_ENTRIES], &[]);
        let (bytes, _) = postings.finish();
        assert_eq!(bytes.len() as u64, MIN_POSTING_BLOCK_LEN);
        assert!(fits(list, MIN_POSTING_BLOCK_LEN));
        assert!(!fits(list, MIN_POSTING_BLOCK_LEN - 1));
    }
}
