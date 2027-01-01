//! Which units of the text, extracted-record and call-graph planes a
//! cleaning has to keep.

use super::*;
use family_units::{plane, Holder, OpenSegments, Sections, UnitBits, Units, PLANES};
use other_readers::{Asked, Known, Readers};
use state_facts::{Fact, ReadFrom, StateFacts};

pub(in crate::data_layer::checkout::storage_upkeep) fn can_rewrite(segment: &Segment) -> bool {
    segment.has_only_sections(
        aft_store::text::KNOWN
            .into_iter()
            .chain(crate::data_layer::graph_store::known_sections()),
    )
}

/// About how many bytes the units `live`, of each kind, take of a segment
/// that holds `held` of each.
pub(in crate::data_layer::checkout::storage_upkeep) fn estimate(
    segment: &Segment,
    held: [u32; PLANES],
    live: [u32; PLANES],
) -> u64 {
    let mut bytes = [0; PLANES];
    for (_, info) in segment.sections() {
        let plane = |known: &[KnownSection]| known.iter().any(|entry| entry.kind == info.id.kind);
        if plane(&aft_store::text::KNOWN) {
            bytes[0] += info.len;
        } else if plane(&aft_store::content::KNOWN) {
            bytes[1] += info.len;
        } else if plane(&aft_store::graph::KNOWN) || plane(&aft_store::graph::KNOWN_OPTIONAL) {
            bytes[2] += info.len;
        }
    }
    // Postings and tables are shared by all units in a section. Spread
    // their cost over the plane, as the disk census does. The writer
    // enforces the real limit independently of this estimate.
    bytes
        .into_iter()
        .zip(live)
        .zip(held)
        .map(|((bytes, live), total)| {
            if total == 0 {
                0
            } else {
                (u128::from(bytes) * u128::from(live)).div_ceil(u128::from(total)) as u64
            }
        })
        .sum()
}

/// The units that some checkout of a generation reads.
pub(super) struct Needed {
    /// By place in the manifest; `None` where nobody reads.
    live: Vec<Option<UnitBits>>,
    /// What each checkout reads, to be carried over to a replacement.
    facts: Vec<(StateRef, Arc<StateFacts>)>,
}

impl Needed {
    /// # Errors
    ///
    /// When a state cannot be read: it could need any unit.
    pub(super) fn of(
        layer: &DataLayer,
        dir: &Path,
        snapshot: &Snapshot,
        segments: &OpenSegments,
    ) -> Result<Self, DataError> {
        let units = Units::open(segments)?;
        let readers = Readers::of(
            &layer.facts,
            dir,
            snapshot,
            &units,
            &Asked {
                besides: &|_| false,
                leave_out_gone: false,
            },
        )?;
        if readers.known != Known::All {
            return Err(DataError::Store(
                "a checkout's state cannot be read".to_string(),
            ));
        }
        let places = 0..segments.entries.len();
        if places
            .clone()
            .any(|place| readers.reads(place) && readers.units(place).is_none())
        {
            return Err(DataError::Store(
                "a checkout may read any unit of a segment".to_string(),
            ));
        }
        let mut live = places
            .map(|place| readers.units(place).cloned())
            .collect::<Vec<_>>();
        if readers.other_version {
            // The state names text and fragments directly. Another
            // extractor's records have names that cannot be worked out here,
            // so keep them all: a process using that extractor may still read
            // them. They are a small part of a family, and a checkout left
            // alone can keep an old graph for weeks.
            for (place, live) in live.iter_mut().enumerate() {
                let held = units.held(place).expect("every segment is open");
                live.get_or_insert_with(|| UnitBits::none_of(held))
                    .insert_all(1);
            }
        }
        let facts = snapshot
            .manifest()
            .checkouts()
            .iter()
            .map(|state| match layer.facts.get(dir, state) {
                Some(Fact::Reads(facts)) => Ok((*state, facts)),
                _ => Err(DataError::Store(
                    "a checkout published meanwhile".to_string(),
                )),
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { live, facts })
    }

    pub(super) fn counts(&self, place: usize) -> [u32; PLANES] {
        self.live[place]
            .as_ref()
            .map_or([0; PLANES], UnitBits::counts)
    }

    /// The units read from the segments at `victims`, each once, from the
    /// newest of them that holds it.
    pub(super) fn moved(
        &self,
        segments: &[Arc<Segment>],
        victims: &HashSet<usize>,
    ) -> Result<HashMap<ReadUnit, Holder>, DataError> {
        let mut moved = HashMap::new();
        let mut places = victims.iter().copied().collect::<Vec<_>>();
        places.sort_unstable();
        for place in places {
            let Some(live) = &self.live[place] else {
                continue;
            };
            let sections = Sections::open(&segments[place])?;
            for (plane, number) in live.iter() {
                moved.insert(sections.unit(plane, number)?, (place, number));
            }
        }
        Ok(moved)
    }

    /// Verifies the whole replacement's keys and counts, using the actual
    /// staged file rather than the list passed to the writer. It must hold
    /// no other unit, which would shadow what a kept segment holds.
    pub(super) fn verify_replacement(
        &self,
        replacement: &Segment,
        sources: &[Arc<Segment>],
        victims: &HashSet<usize>,
        stop: &dyn Fn() -> bool,
    ) -> Result<bool, DataError> {
        let next = Sections::open(replacement)?;
        let mut copied = [0; PLANES];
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
        for (unit, (place, ordinal)) in self.moved(sources, victims)? {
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
        if next.held() != copied {
            return Err(DataError::Store(
                "the replacement holds an unexpected unit".into(),
            ));
        }
        Ok(true)
    }

    /// What each checkout that read from the segments at `victims` reads once
    /// `replacement`, of `len` bytes, holds their units instead. Each unit
    /// is looked up there by its key: the segments number their units
    /// differently.
    pub(super) fn carried_over(
        &self,
        replacement: &Segment,
        len: u64,
        sources: &[Arc<Segment>],
        victims: &HashSet<usize>,
    ) -> Result<Vec<(StateRef, Arc<StateFacts>)>, DataError> {
        let next = Sections::open(replacement)?;
        let held = next.held();
        // By the segment a unit was in, its kind and its number there.
        let mut numbers = HashMap::<SegmentId, HashMap<(usize, u32), u32>>::new();
        for &place in victims {
            let Some(live) = &self.live[place] else {
                continue;
            };
            let sections = Sections::open(&sources[place])?;
            let mut moved = HashMap::new();
            for (plane, number) in live.iter() {
                let to = next.find(sections.unit(plane, number)?)?.ok_or_else(|| {
                    DataError::Store("the replacement misses a unit a checkout reads".into())
                })?;
                moved.insert((plane, number), to);
            }
            numbers.insert(sources[place].id(), moved);
        }
        let victims = victims
            .iter()
            .map(|&place| sources[place].id())
            .collect::<HashSet<_>>();
        let entry = aft_store::family::SegmentEntry {
            id: replacement.id(),
            len,
        };
        let mut carried = Vec::new();
        for (state, facts) in &self.facts {
            let mut units = UnitBits::none_of(held);
            let mut moves = false;
            let mut reads = Vec::with_capacity(facts.reads.len());
            for read in &facts.reads {
                if !victims.contains(&read.segment()) {
                    reads.push(read.clone());
                    continue;
                }
                moves = true;
                let numbers = &numbers[&read.segment()];
                for (plane, number) in read.units().iter() {
                    units.insert(plane, numbers[&(plane, number)]);
                }
            }
            if moves {
                reads.push(ReadFrom::new(entry, units));
                carried.push((
                    *state,
                    Arc::new(StateFacts {
                        reads,
                        ..(**facts).clone()
                    }),
                ));
            }
        }
        Ok(carried)
    }
}
