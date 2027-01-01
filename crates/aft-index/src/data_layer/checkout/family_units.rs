//! The units that one generation's segments hold, and which of them a
//! checkout's state reads.
//!
//! A segment numbers its units: its text units, then its content records,
//! then its call-graph fragments. [`UnitBits`] names some of them by those
//! numbers, which mean nothing for any other segment.

use super::state_facts::{Graph, ReadFrom, Sketch, StateFacts, MOST_MISSING};
use super::*;
use aft_store::family::SegmentEntry;

/// Where a unit is: the place of its segment in the manifest, and its number
/// among the units of its kind there.
pub(super) type Holder = (usize, u32);

/// The kinds of unit, in the order a segment numbers them.
pub(super) const PLANES: usize = 3;

pub(super) fn plane(unit: ReadUnit) -> usize {
    match unit {
        ReadUnit::Text(_) => 0,
        ReadUnit::Record(_) => 1,
        ReadUnit::Fragment(_) => 2,
    }
}

/// Some of the units of one segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct UnitBits {
    /// How many units of each kind the segment holds.
    held: [u32; PLANES],
    words: Box<[u64]>,
}

impl UnitBits {
    pub(super) fn none_of(held: [u32; PLANES]) -> Self {
        let units = held.iter().map(|count| *count as usize).sum::<usize>();
        Self {
            held,
            words: vec![0; units.div_ceil(64)].into(),
        }
    }

    pub(super) fn held(&self) -> [u32; PLANES] {
        self.held
    }

    fn first_of(&self, plane: usize) -> usize {
        self.held[..plane]
            .iter()
            .map(|count| *count as usize)
            .sum::<usize>()
    }

    fn at(&self, plane: usize, number: u32) -> usize {
        assert!(
            number < self.held[plane],
            "a unit its segment does not hold"
        );
        self.first_of(plane) + number as usize
    }

    pub(super) fn insert(&mut self, plane: usize, number: u32) {
        let at = self.at(plane, number);
        self.words[at / 64] |= 1 << (at % 64);
    }

    /// Adds every unit of `plane`.
    pub(super) fn insert_all(&mut self, plane: usize) {
        for number in 0..self.held[plane] {
            self.insert(plane, number);
        }
    }

    pub(super) fn contains(&self, plane: usize, number: u32) -> bool {
        let at = self.at(plane, number);
        self.words[at / 64] & (1 << (at % 64)) != 0
    }

    /// Adds the units of `other`, which are of the same segment.
    pub(super) fn add(&mut self, other: &Self) {
        assert_eq!(self.held, other.held, "units of two segments");
        for (word, more) in self.words.iter_mut().zip(&other.words) {
            *word |= more;
        }
    }

    /// Whether any unit is in both, which are of the same segment.
    pub(super) fn meets(&self, other: &Self) -> bool {
        assert_eq!(self.held, other.held, "units of two segments");
        self.words
            .iter()
            .zip(&other.words)
            .any(|(word, other)| word & other != 0)
    }

    /// These units without those of `other`, which are of the same segment.
    pub(super) fn without(&self, other: &Self) -> Self {
        assert_eq!(self.held, other.held, "units of two segments");
        Self {
            held: self.held,
            words: self
                .words
                .iter()
                .zip(&other.words)
                .map(|(word, other)| word & !other)
                .collect(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.words.iter().all(|word| *word == 0)
    }

    pub(super) fn counts(&self) -> [u32; PLANES] {
        let mut counts = [0; PLANES];
        for (plane, _) in self.iter() {
            counts[plane] += 1;
        }
        counts
    }

    /// Each unit's kind and number, ascending.
    pub(super) fn iter(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        let [texts, records, _] = self.held.map(|count| count as usize);
        self.words
            .iter()
            .enumerate()
            .flat_map(move |(index, word)| {
                let mut left = *word;
                std::iter::from_fn(move || {
                    let bit = left.trailing_zeros() as usize;
                    left &= left.checked_sub(1)?;
                    let at = index * 64 + bit;
                    let (plane, first) = if at < texts {
                        (0, 0)
                    } else if at < texts + records {
                        (1, texts)
                    } else {
                        (2, texts + records)
                    };
                    Some((plane, u32::try_from(at - first).expect("a unit's number")))
                })
            })
    }

    #[cfg(test)]
    pub(super) fn heap_bytes(&self) -> usize {
        std::mem::size_of_val(&*self.words)
    }
}

/// The segments of one generation, and those a writer has finished and is
/// about to add to it, oldest first.
pub(super) struct OpenSegments {
    pub(super) entries: Vec<SegmentEntry>,
    /// `None` for one this build cannot read: an older format version, or
    /// damaged.
    pub(super) opened: Vec<Option<Arc<Segment>>>,
}

impl OpenSegments {
    /// # Errors
    ///
    /// When a segment cannot be read for another reason, such as one a newer
    /// build wrote: none is ever taken for unused then.
    pub(super) fn of(snapshot: &Snapshot, cache: &Arc<BlockCache>) -> Result<Self, DataError> {
        let known = known_sections();
        let entries = snapshot.manifest().segments().to_vec();
        let mut opened = Vec::with_capacity(entries.len());
        for entry in &entries {
            opened.push(
                match snapshot.open_shared_segment(entry.id, &known, cache) {
                    Ok(segment) => Some(segment),
                    Err(error) if error.is_unusable_file() => None,
                    Err(error) => return Err(DataError::store(error)),
                },
            );
        }
        Ok(Self { entries, opened })
    }

    /// Adds the segments `staged`, which `session` finished and has not
    /// published.
    pub(super) fn add_staged(
        &mut self,
        session: &aft_store::family::WriteSession<'_>,
        staged: &[SegmentId],
        cache: &Arc<BlockCache>,
    ) -> Result<(), DataError> {
        let known = known_sections();
        for &id in staged {
            let (segment, len) = session
                .open_staged_segment(id, &known, Arc::clone(cache))
                .map_err(DataError::store)?;
            self.entries.push(SegmentEntry { id, len });
            self.opened.push(Some(Arc::new(segment)));
        }
        Ok(())
    }

    pub(super) fn place(&self, id: SegmentId) -> Option<usize> {
        self.entries
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
    }

    /// Whether the segment at `place` holds vectors. What reads those is
    /// another question than who reads its other units.
    pub(super) fn has_vectors(&self, place: usize) -> bool {
        self.opened[place]
            .as_deref()
            .is_some_and(super::super::vectors::has_vectors)
    }
}

/// The unit tables of one segment.
pub(super) struct Sections<'s> {
    pub(super) text: Option<TextSegment<'s>>,
    pub(super) content: Option<ContentSegment<'s>>,
    pub(super) graph: Option<GraphSegment<'s>>,
}

impl<'s> Sections<'s> {
    pub(super) fn open(segment: &'s Segment) -> Result<Self, DataError> {
        Ok(Self {
            text: TextSegment::open(segment).map_err(DataError::store)?,
            content: ContentSegment::open(segment).map_err(DataError::store)?,
            graph: GraphSegment::open(segment).map_err(DataError::store)?,
        })
    }

    /// How many units of each kind the segment holds.
    pub(super) fn held(&self) -> [u32; PLANES] {
        [
            self.text.as_ref().map_or(0, TextSegment::len),
            self.content.as_ref().map_or(0, ContentSegment::len),
            self.graph.as_ref().map_or(0, GraphSegment::len),
        ]
    }

    pub(super) fn find(&self, unit: ReadUnit) -> Result<Option<u32>, DataError> {
        match unit {
            ReadUnit::Text(key) => self.text.as_ref().map(|text| text.find(key)),
            ReadUnit::Record(key) => self.content.as_ref().map(|content| content.find(key)),
            ReadUnit::Fragment(key) => self.graph.as_ref().map(|graph| graph.find(key)),
        }
        .transpose()
        .map(Option::flatten)
        .map_err(DataError::store)
    }

    /// The key of the unit `number` of `plane`. Units are numbered in the
    /// order of their keys.
    pub(super) fn key(&self, plane: usize, number: u32) -> Result<Digest128, DataError> {
        match plane {
            0 => self
                .text
                .as_ref()
                .expect("it holds a text unit")
                .key(number)
                .map(|key| key.digest()),
            1 => self
                .content
                .as_ref()
                .expect("it holds a content record")
                .key(number)
                .map(|key| key.digest()),
            _ => self
                .graph
                .as_ref()
                .expect("it holds a fragment")
                .key(number)
                .map(|key| key.digest()),
        }
        .map_err(DataError::store)
    }

    /// The unit `number` of `plane`.
    pub(super) fn unit(&self, plane: usize, number: u32) -> Result<ReadUnit, DataError> {
        let key = self.key(plane, number)?;
        Ok(match plane {
            0 => ReadUnit::Text(ContentKey::from_digest(key)),
            1 => ReadUnit::Record(RecordKey::from_digest(key)),
            _ => ReadUnit::Fragment(FragmentKey::from_digest(key)),
        })
    }

    fn is_indexed(&self, number: u32) -> Result<bool, DataError> {
        let text = self.text.as_ref().expect("a text unit's segment has text");
        let unit = text.unit(number).map_err(DataError::store)?;
        Ok(unit.status == TextStatus::Indexed)
    }

    /// Whether the unit `number` of `plane` can be read: its blocks pass
    /// their checks. Of a text, only its own entry is looked at; its
    /// postings are spread over the segment.
    fn is_readable(&self, plane: usize, number: u32) -> bool {
        match plane {
            0 => self
                .text
                .as_ref()
                .is_some_and(|text| text.unit(number).is_ok()),
            1 => self.content.as_ref().is_some_and(|content| {
                content.surface(number).is_ok() && content.body(number).is_ok()
            }),
            _ => self
                .graph
                .as_ref()
                .is_some_and(|graph| graph.fragment(number).is_ok() && graph.slice(number).is_ok()),
        }
    }
}

/// Finds units in the segments of one generation, each in the newest segment
/// that holds it, as readers do.
///
/// Worktrees of one repository name mostly the same units, and where those
/// are doesn't depend on who asks. So a reader of many states, one after
/// another, looks each unit up once.
pub(super) struct Units<'s> {
    segments: &'s OpenSegments,
    /// By place in the manifest; `None` for a segment this build cannot read.
    sections: Vec<Option<Sections<'s>>>,
    /// The places that are searched, newest first.
    searched: Vec<usize>,
    texts: Option<HashMap<ContentKey, Holder>>,
    records: HashMap<RecordKey, Option<Holder>>,
    fragments: HashMap<FragmentKey, Option<Holder>>,
}

impl<'s> Units<'s> {
    pub(super) fn open(segments: &'s OpenSegments) -> Result<Self, DataError> {
        Self::open_among(segments, |_| true)
    }

    /// Like [`Self::open`], searching only the places `among` accepts.
    pub(super) fn open_among(
        segments: &'s OpenSegments,
        among: impl Fn(usize) -> bool,
    ) -> Result<Self, DataError> {
        let sections = segments
            .opened
            .iter()
            .map(|segment| segment.as_deref().map(Sections::open).transpose())
            .collect::<Result<Vec<_>, _>>()?;
        let searched = (0..sections.len())
            .rev()
            .filter(|&place| sections[place].is_some() && among(place))
            .collect();
        Ok(Self {
            segments,
            sections,
            searched,
            texts: None,
            records: HashMap::new(),
            fragments: HashMap::new(),
        })
    }

    pub(super) fn segments(&self) -> &'s OpenSegments {
        self.segments
    }

    pub(super) fn sections(&self, place: usize) -> Option<&Sections<'s>> {
        self.sections[place].as_ref()
    }

    pub(super) fn held(&self, place: usize) -> Option<[u32; PLANES]> {
        self.sections[place].as_ref().map(Sections::held)
    }

    /// The newest segment that holds `unit`, without looking at the others'
    /// answers: for a few units.
    pub(super) fn newest(&self, unit: ReadUnit) -> Result<Option<Holder>, DataError> {
        for &place in &self.searched {
            let sections = self.sections[place].as_ref().expect("searched are open");
            #[cfg(test)]
            publication_tests::note_holder_probe();
            if let Some(number) = sections.find(unit)? {
                return Ok(Some((place, number)));
            }
        }
        Ok(None)
    }

    /// Of `units`, those a live segment already holds, so a new one need not.
    /// A text counts only when it is indexed there, and a unit that fails
    /// its checks doesn't count: storing it again is what heals it.
    pub(super) fn stored(
        &self,
        units: impl IntoIterator<Item = ReadUnit>,
    ) -> Result<SharedWith, DataError> {
        let mut stored = SharedWith::default();
        for unit in units {
            let Some((place, number)) = self.newest(unit)? else {
                continue;
            };
            let sections = self.sections[place].as_ref().expect("a holder is open");
            let readable = sections.is_readable(plane(unit), number);
            if readable && (plane(unit) != 0 || sections.is_indexed(number)?) {
                stored.insert(unit, place);
            }
        }
        Ok(stored)
    }

    /// Whether the text at `holder` is indexed.
    pub(super) fn is_indexed(&self, (place, number): Holder) -> Result<bool, DataError> {
        let sections = self.sections[place].as_ref().expect("a holder is open");
        sections.is_indexed(number)
    }

    fn newest_text(&mut self, key: ContentKey) -> Result<Option<Holder>, DataError> {
        if self.texts.is_none() {
            let mut texts = HashMap::new();
            for &place in self.searched.iter().rev() {
                let sections = self.sections[place].as_ref().expect("searched are open");
                let Some(text) = &sections.text else {
                    continue;
                };
                for (number, key) in text
                    .keys()
                    .map_err(DataError::store)?
                    .into_iter()
                    .enumerate()
                {
                    let number = u32::try_from(number).expect("a segment holds fewer units");
                    texts.insert(key, (place, number));
                }
            }
            self.texts = Some(texts);
        }
        let texts = self.texts.as_ref().expect("made above");
        Ok(texts.get(&key).copied())
    }

    fn newest_record(&mut self, key: RecordKey) -> Result<Option<Holder>, DataError> {
        if let Some(found) = self.records.get(&key) {
            return Ok(*found);
        }
        let found = self.newest(ReadUnit::Record(key))?;
        self.records.insert(key, found);
        Ok(found)
    }

    fn newest_fragment(&mut self, key: FragmentKey) -> Result<Option<Holder>, DataError> {
        if let Some(found) = self.fragments.get(&key) {
            return Ok(*found);
        }
        let found = self.newest(ReadUnit::Fragment(key))?;
        self.fragments.insert(key, found);
        Ok(found)
    }

    /// What `state` reads from these segments: each unit it names from the
    /// newest that holds it. `graph` says whose call graph the state names,
    /// and `max_indexed_len` is the length above which a text has no index.
    pub(super) fn facts_of(
        &mut self,
        state: &CheckoutState,
        graph: Graph,
        max_indexed_len: u64,
    ) -> Result<StateFacts, DataError> {
        let mut read = vec![None; self.sections.len()];
        let mut missing = Vec::new();
        let mut wants_unusable = false;
        let mut note = |sections: &[Option<Sections<'_>>], plane, (place, number): Holder| {
            read[place]
                .get_or_insert_with(|| {
                    let held = sections[place].as_ref().map(Sections::held);
                    UnitBits::none_of(held.expect("a holder is open"))
                })
                .insert(plane, number);
        };
        for (position, record) in state.paths().iter().enumerate() {
            let fragment = state.fragment(position);
            match self.newest_text(record.content)? {
                Some(holder) => note(&self.sections, 0, holder),
                None if record.kind == PathKind::Text && record.stat.size <= max_indexed_len => {
                    wants_unusable = true;
                    missing.push(ReadUnit::Text(record.content));
                }
                None => {}
            }
            if !record.language.is_empty() {
                let key = crate::data_layer::content::record_key(record.content, &record.language);
                match self.newest_record(key)? {
                    Some(holder) => note(&self.sections, 1, holder),
                    None => {
                        wants_unusable = true;
                        // Readers take a file's record together with its
                        // fragment, and a configuration file's alone. Any
                        // other path is served without one: a file that
                        // could not be parsed, and every file of a checkout
                        // without a call graph. Nor can this build say what
                        // another version's record would be called.
                        if graph == Graph::Current
                            && (fragment.is_some()
                                || crate::data_layer::content::is_config_language(&record.language))
                        {
                            missing.push(ReadUnit::Record(key));
                        }
                    }
                }
            }
            if let Some(fragment) = fragment {
                let key = FragmentKey::from_digest(fragment);
                match self.newest_fragment(key)? {
                    Some(holder) => note(&self.sections, 2, holder),
                    None => {
                        wants_unusable = true;
                        missing.push(ReadUnit::Fragment(key));
                    }
                }
            }
        }
        let many_missing = missing.len() > MOST_MISSING;
        if many_missing {
            missing = Vec::new();
        }
        let entries = &self.segments.entries;
        Ok(StateFacts {
            reads: read
                .into_iter()
                .zip(entries)
                .filter_map(|(units, entry)| units.map(|units| ReadFrom::new(*entry, units)))
                .collect(),
            missing,
            many_missing,
            looked_through: entries.last().map_or(SegmentId::new(0), |entry| entry.id),
            wants_unusable,
            root: state.root().map(Path::to_path_buf),
            graph,
            sketch: Sketch::of(state),
            vectors: None,
        })
    }
}

/// Units a new segment need not hold, each with the place in the manifest of
/// a live segment that does.
#[derive(Default)]
pub(super) struct SharedWith(HashMap<ReadUnit, usize>);

impl SharedWith {
    pub(super) fn insert(&mut self, unit: ReadUnit, place: usize) {
        self.0.insert(unit, place);
    }

    pub(super) fn holds(&self, unit: ReadUnit) -> bool {
        self.0.contains_key(&unit)
    }

    /// Keeps the units held by the segments `keep` accepts.
    pub(super) fn retain(&mut self, keep: impl Fn(usize) -> bool) {
        self.0.retain(|_, place| keep(*place));
    }

    /// The places of the [`SHARE_FROM`] segments that hold the most of the
    /// units; between equals, the newer.
    pub(super) fn best_holders(&self) -> HashSet<usize> {
        let mut serves = HashMap::<usize, usize>::new();
        for place in self.0.values() {
            *serves.entry(*place).or_default() += 1;
        }
        let mut ranked = serves.into_iter().collect::<Vec<_>>();
        ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
        ranked
            .into_iter()
            .take(SHARE_FROM)
            .map(|(holder, _)| holder)
            .collect()
    }

    /// Leaves the units out of `text` and `sections`, and returns how many
    /// of each it left out. The checkout writing the segment then reads them
    /// from where they are.
    pub(super) fn leave_out(
        &self,
        text: Option<&mut TextSectionsBuilder>,
        sections: Option<&mut SectionsWriter<'_>>,
    ) -> SharedUnits {
        let mut left = SharedUnits::default();
        if let Some(text) = text {
            let before = text.len();
            text.retain(|key| !self.holds(ReadUnit::Text(key)));
            left.text_units = before - text.len();
        }
        if let Some(sections) = sections {
            (left.records, left.fragments) = sections.leave_out(
                |key| self.holds(ReadUnit::Record(key)),
                |key| self.holds(ReadUnit::Fragment(key)),
            );
        }
        left
    }
}

/// The records and fragments `sections` is about to write.
pub(super) fn units_of(sections: &mut SectionsWriter<'_>) -> Vec<ReadUnit> {
    let mut units = Vec::new();
    let mut fragments = Vec::new();
    sections.leave_out(
        |key| {
            units.push(ReadUnit::Record(key));
            false
        },
        |key| {
            fragments.push(ReadUnit::Fragment(key));
            false
        },
    );
    units.append(&mut fragments);
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every unit gets a bit of its own, also where the kinds meet inside one
    /// word and where a kind has no unit at all.
    #[test]
    fn units_of_each_kind_keep_their_numbers() {
        for held in [[3, 70, 5], [0, 64, 1], [64, 0, 64], [1, 1, 0]] {
            let every = (0..PLANES)
                .flat_map(|plane| (0..held[plane]).map(move |number| (plane, number)))
                .collect::<Vec<_>>();
            let mut bits = UnitBits::none_of(held);
            assert!(bits.is_empty());
            for &(plane, number) in &every {
                assert!(!bits.contains(plane, number));
                bits.insert(plane, number);
                assert!(bits.contains(plane, number));
            }
            assert_eq!(bits.iter().collect::<Vec<_>>(), every);
            assert_eq!(bits.counts(), held);

            let mut records = UnitBits::none_of(held);
            records.insert_all(1);
            assert_eq!(records.counts(), [0, held[1], 0]);
            let left = bits.without(&records);
            assert_eq!(left.counts(), [held[0], 0, held[2]]);
            assert!(!left.meets(&records));
            records.add(&left);
            assert_eq!(records, bits);
        }
    }

    #[test]
    #[should_panic(expected = "units of two segments")]
    fn units_of_two_segments_are_never_put_together() {
        UnitBits::none_of([1, 2, 3]).add(&UnitBits::none_of([3, 2, 1]));
    }
}
