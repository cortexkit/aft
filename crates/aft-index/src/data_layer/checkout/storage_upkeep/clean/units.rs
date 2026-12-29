//! Unit reachability for the text, extracted-record and call-graph planes.

use super::*;

type Holder = (usize, u32);

pub(super) fn can_rewrite(segment: &Segment) -> bool {
    segment.has_only_sections(
        aft_store::text::KNOWN
            .into_iter()
            .chain(crate::data_layer::graph_store::known_sections()),
    )
}

pub(super) struct Sections<'a> {
    text: Option<TextSegment<'a>>,
    content: Option<ContentSegment<'a>>,
    graph: Option<GraphSegment<'a>>,
    bytes: [u64; 3],
}

impl<'a> Sections<'a> {
    pub(super) fn open(segment: &'a Segment) -> Result<Self, DataError> {
        let mut bytes = [0; 3];
        for (_, info) in segment.sections() {
            let plane =
                |known: &[KnownSection]| known.iter().any(|entry| entry.kind == info.id.kind);
            if plane(&aft_store::text::KNOWN) {
                bytes[0] += info.len;
            } else if plane(&aft_store::content::KNOWN) {
                bytes[1] += info.len;
            } else if plane(&aft_store::graph::KNOWN) || plane(&aft_store::graph::KNOWN_OPTIONAL) {
                bytes[2] += info.len;
            }
        }
        Ok(Self {
            text: TextSegment::open(segment).map_err(DataError::store)?,
            content: ContentSegment::open(segment).map_err(DataError::store)?,
            graph: GraphSegment::open(segment).map_err(DataError::store)?,
            bytes,
        })
    }

    fn counts(&self) -> [u32; 3] {
        [
            self.text.as_ref().map_or(0, TextSegment::len),
            self.content.as_ref().map_or(0, ContentSegment::len),
            self.graph.as_ref().map_or(0, GraphSegment::len),
        ]
    }

    pub(super) fn estimate(&self, live: [u32; 3]) -> u64 {
        // Postings and tables are shared by all units in a section. Spread
        // their cost over the plane, as the disk census does. The writer
        // enforces the real limit independently of this estimate.
        self.bytes
            .into_iter()
            .zip(live)
            .zip(self.counts())
            .map(|((bytes, live), total)| {
                if total == 0 {
                    0
                } else {
                    (u128::from(bytes) * u128::from(live)).div_ceil(u128::from(total)) as u64
                }
            })
            .sum()
    }

    fn find(&self, unit: ReadUnit) -> Result<Option<u32>, DataError> {
        match unit {
            ReadUnit::Text(key) => self.text.as_ref().map(|text| text.find(key)),
            ReadUnit::Record(key) => self.content.as_ref().map(|content| content.find(key)),
            ReadUnit::Fragment(key) => self.graph.as_ref().map(|graph| graph.find(key)),
        }
        .transpose()
        .map(Option::flatten)
        .map_err(DataError::store)
    }
}

fn plane(unit: ReadUnit) -> usize {
    match unit {
        ReadUnit::Text(_) => 0,
        ReadUnit::Record(_) => 1,
        ReadUnit::Fragment(_) => 2,
    }
}

#[derive(Debug)]
pub(super) struct Needed {
    holders: HashMap<ReadUnit, Option<Holder>>,
    counts: Vec<[u32; 3]>,
}

impl Needed {
    pub(super) fn read(
        snapshot: &Snapshot,
        sections: &[Sections<'_>],
        stop: &dyn Fn() -> bool,
    ) -> Result<Option<Self>, DataError> {
        let mut needed = Self {
            holders: HashMap::new(),
            counts: vec![[0; 3]; sections.len()],
        };
        let mut other_extractor = false;
        for entry in snapshot.manifest().checkouts() {
            let mut dependencies = crate::data_layer::content::GraphDependencies::default();
            let state = snapshot
                .checkout_state_with_paths(entry.checkout, |path| dependencies.observe(path))
                .map_err(DataError::store)?
                .ok_or_else(|| DataError::Store("a named checkout state is missing".into()))?;
            let current = dependencies.validate(&state).is_some();
            for (position, path) in state.paths().iter().enumerate() {
                if stop() {
                    return Ok(None);
                }
                needed.note(ReadUnit::Text(path.content), sections)?;
                if !path.language.is_empty() {
                    let key = crate::data_layer::content::record_key(path.content, &path.language);
                    needed.note(ReadUnit::Record(key), sections)?;
                }
                if let Some(fragment) = state.fragment(position) {
                    other_extractor |= !current;
                    needed.note(
                        ReadUnit::Fragment(FragmentKey::from_digest(fragment)),
                        sections,
                    )?;
                }
            }
        }
        // The state names text and fragments directly. Another extractor's records
        // have names that cannot be worked out here, so keep them all: a process
        // using that extractor may still read them. They are a small part of a
        // family, and a checkout left alone can keep an old graph for weeks.
        if other_extractor && !needed.note_every_record(sections, stop)? {
            return Ok(None);
        }
        Ok(Some(needed))
    }

    /// `false` when it was stopped.
    fn note_every_record(
        &mut self,
        sections: &[Sections<'_>],
        stop: &dyn Fn() -> bool,
    ) -> Result<bool, DataError> {
        // Newest first, because a lookup reads the newest holder.
        for (place, sections) in sections.iter().enumerate().rev() {
            let Some(content) = &sections.content else {
                continue;
            };
            for ordinal in 0..content.len() {
                if stop() {
                    return Ok(false);
                }
                let key = content.key(ordinal).map_err(DataError::store)?;
                let unit = ReadUnit::Record(key);
                if let std::collections::hash_map::Entry::Vacant(entry) = self.holders.entry(unit) {
                    entry.insert(Some((place, ordinal)));
                    self.counts[place][plane(unit)] += 1;
                }
            }
        }
        Ok(true)
    }

    fn note(&mut self, unit: ReadUnit, sections: &[Sections<'_>]) -> Result<(), DataError> {
        let std::collections::hash_map::Entry::Vacant(entry) = self.holders.entry(unit) else {
            return Ok(());
        };
        // The text locator, record lookup and fragment lookup read the newest
        // holder. For text that includes an unindexed unit shadowing an older
        // indexed unit, not just entries with postings.
        for (place, sections) in sections.iter().enumerate().rev() {
            if let Some(ordinal) = sections.find(unit)? {
                self.counts[place][plane(unit)] += 1;
                entry.insert(Some((place, ordinal)));
                return Ok(());
            }
        }
        entry.insert(None);
        Ok(())
    }

    pub(super) fn counts(&self, place: usize) -> [u32; 3] {
        self.counts[place]
    }

    pub(super) fn moved<'a>(
        &'a self,
        victims: &'a HashSet<usize>,
    ) -> impl Iterator<Item = (ReadUnit, Holder)> + 'a {
        self.holders.iter().filter_map(|(&unit, &holder)| {
            holder
                .filter(|(place, _)| victims.contains(place))
                .map(|holder| (unit, holder))
        })
    }

    /// A kept holder still answers with the same bytes; it cannot be
    /// shadowed unless the replacement has an extra unit. Verify the whole
    /// replacement's keys and counts, using the actual staged file rather
    /// than the list passed to the writer.
    pub(super) fn verify_replacement(
        &self,
        replacement: &Segment,
        sources: &[Arc<Segment>],
        victims: &HashSet<usize>,
        stop: &dyn Fn() -> bool,
    ) -> Result<bool, DataError> {
        let next = Sections::open(replacement)?;
        let mut copied = [0; 3];
        let source_texts = sources
            .iter()
            .enumerate()
            .map(|(place, segment)| {
                if victims.contains(&place) {
                    TextSegment::open(segment).map_err(DataError::store)
                } else {
                    Ok(None)
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        for (unit, (place, ordinal)) in self.moved(victims) {
            if stop() {
                return Ok(false);
            }
            let Some(to) = next.find(unit)? else {
                return Err(DataError::Store(
                    "the replacement does not hold a unit a checkout reads".into(),
                ));
            };
            if matches!(unit, ReadUnit::Text(_)) {
                let old = source_texts[place].as_ref().expect("text source is open");
                let new = next.text.as_ref().expect("text replacement is open");
                if old.unit(ordinal).map_err(DataError::store)?
                    != new.unit(to).map_err(DataError::store)?
                {
                    return Err(DataError::Store(
                        "the replacement changed a checkout's text unit".into(),
                    ));
                }
            }
            copied[plane(unit)] += 1;
        }
        if next.counts() != copied {
            return Err(DataError::Store(
                "the replacement holds an unexpected unit".into(),
            ));
        }
        Ok(true)
    }
}
