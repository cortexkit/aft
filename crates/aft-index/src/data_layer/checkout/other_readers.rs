//! What the family's other checkouts read, and which segments nobody reads
//! any more.
//!
//! A publication of changes never reads another checkout's state. It goes by
//! what the process already knows about each (see [`super::state_facts`]),
//! and a state it knows nothing about may read anything: then no segment is
//! retired, and none counts as read by this checkout alone. The storage
//! upkeep reads the unknown states, one after another, and gives back what
//! publications had to leave.
//!
//! A whole build and a fold decide what to share by what the others read, so
//! they read the unknown states themselves. Both are rare, and read a state
//! only once in the life of the process.

use super::family_units::{OpenSegments, UnitBits, Units};
use super::state_facts::{Fact, FactStore, Graph, StateFacts, VectorsRead};
use super::*;
use crate::data_layer::vectors::VectorReach;
use aft_store::family::{StateRef, WriteSession};

/// How much is known about what the other checkouts read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Known {
    All,
    /// Somebody's state was not read yet, or what it read from is gone.
    Some,
    /// A state this build cannot read: what it reads is never known.
    Never,
}

/// What some checkouts read from one segment.
#[derive(Clone, Debug)]
enum Read {
    Nothing,
    Units(UnitBits),
    /// This build cannot read the segment, and somebody may need it.
    Whole,
}

/// What some checkouts of a generation read, taken together.
pub(super) struct Readers {
    /// Checkouts whose folder is gone. They read nothing any more.
    pub(super) gone: Vec<CheckoutId>,
    pub(super) known: Known,
    /// One of them names a call graph of another version, whose content
    /// records this build cannot tell apart.
    pub(super) other_version: bool,
    /// By place in the manifest.
    read: Vec<Read>,
}

/// Which checkouts [`Readers::of`] asks about.
pub(super) struct Asked<'a> {
    pub(super) besides: &'a dyn Fn(CheckoutId) -> bool,
    /// Whether a checkout whose folder is gone is left out, to be retired.
    pub(super) leave_out_gone: bool,
}

impl Readers {
    /// What the checkouts of `snapshot` that `asked` accepts read, as far as
    /// `facts` say. `units` may hold segments that are not published yet.
    pub(super) fn of(
        facts: &FactStore,
        family: &Path,
        snapshot: &Snapshot,
        units: &Units<'_>,
        asked: &Asked<'_>,
    ) -> Result<Self, DataError> {
        let mut readers = Self {
            gone: Vec::new(),
            known: Known::All,
            other_version: false,
            read: units
                .segments()
                .entries
                .iter()
                .map(|_| Read::Nothing)
                .collect(),
        };
        for state in snapshot.manifest().checkouts() {
            if (asked.besides)(state.checkout) {
                continue;
            }
            match facts.get(family, state) {
                Some(Fact::Reads(facts)) => {
                    if asked.leave_out_gone && facts.root.as_deref().is_some_and(folder_is_gone) {
                        readers.gone.push(state.checkout);
                    } else if !readers.add(&facts, units)? {
                        readers.doubt(Known::Some);
                    }
                }
                Some(Fact::Unreadable) => readers.doubt(Known::Never),
                None => readers.doubt(Known::Some),
            }
        }
        Ok(readers)
    }

    fn doubt(&mut self, known: Known) {
        if self.known != Known::Never {
            self.known = known;
        }
    }

    /// Adds what `facts` say a state reads. `false` when a segment they name
    /// is not there any more, so the state has to be read again.
    pub(super) fn add(&mut self, facts: &StateFacts, units: &Units<'_>) -> Result<bool, DataError> {
        let Some(read) = reads_of(facts, units)? else {
            return Ok(false);
        };
        self.other_version |= facts.graph == Graph::Other;
        for (place, read) in read {
            match (&mut self.read[place], read) {
                (Read::Units(known), Read::Units(more)) => known.add(&more),
                (Read::Whole, _) => {}
                (known, read) => *known = read,
            }
        }
        Ok(true)
    }

    /// Whether anybody reads from the segment at `place`.
    pub(super) fn reads(&self, place: usize) -> bool {
        !matches!(self.read[place], Read::Nothing)
    }

    /// The units somebody reads from the segment at `place`.
    pub(super) fn units(&self, place: usize) -> Option<&UnitBits> {
        match &self.read[place] {
            Read::Units(units) => Some(units),
            Read::Nothing | Read::Whole => None,
        }
    }
}

/// Where a state reads, by place among the segments of `units`; `None` when
/// a segment `facts` name is gone.
fn reads_of(
    facts: &StateFacts,
    units: &Units<'_>,
) -> Result<Option<Vec<(usize, Read)>>, DataError> {
    let segments = units.segments();
    let mut reads = Vec::with_capacity(facts.reads.len());
    for read in &facts.reads {
        let Some(place) = segments.place(read.segment()) else {
            return Ok(None);
        };
        reads.push((
            place,
            match units.held(place) {
                Some(held) => match read.units_in(&segments.entries[place], held) {
                    Some(units) => Read::Units(units.clone()),
                    None => return Ok(None),
                },
                None => Read::Whole,
            },
        ));
    }
    if facts.wants_unusable {
        for place in 0..segments.entries.len() {
            if units.held(place).is_none() {
                reads.push((place, Read::Whole));
            }
        }
    }
    if !facts.many_missing && facts.missing.is_empty() {
        return Ok(Some(reads));
    }
    // A segment written since may hold what the state misses.
    let first = segments
        .entries
        .partition_point(|entry| entry.id <= facts.looked_through);
    for place in first..segments.entries.len() {
        let Some(sections) = units.sections(place) else {
            continue;
        };
        if facts.many_missing {
            reads.push((place, Read::Whole));
            continue;
        }
        let mut found = UnitBits::none_of(sections.held());
        for &unit in &facts.missing {
            if let Some(number) = sections.find(unit)? {
                found.insert(super::family_units::plane(unit), number);
            }
        }
        if !found.is_empty() {
            reads.push((place, Read::Units(found)));
        }
    }
    Ok(Some(reads))
}

/// The places of the segments a state reads from; `None` when one of them is
/// gone.
pub(super) fn places_read(
    facts: &StateFacts,
    units: &Units<'_>,
) -> Result<Option<HashSet<usize>>, DataError> {
    Ok(reads_of(facts, units)?.map(|read| read.into_iter().map(|(place, _)| place).collect()))
}

/// Which vector segments a state reads, for [`fill`] to keep with the rest.
pub(super) struct VectorPlace<'a, 's> {
    pub(super) reach: &'a VectorReach<'s>,
    /// The places in the manifest of the segments `reach` was opened over.
    pub(super) places: &'a [usize],
    pub(super) looked_at: Arc<[SegmentId]>,
}

impl VectorPlace<'_, '_> {
    pub(super) fn read_by(
        &self,
        state: &CheckoutState,
        segments: &OpenSegments,
    ) -> Result<VectorsRead, DataError> {
        let mut needed = vec![false; self.places.len()];
        self.reach.mark(state, &mut HashSet::new(), &mut needed)?;
        Ok(VectorsRead {
            reads: self
                .places
                .iter()
                .zip(needed)
                .filter(|(_, needed)| *needed)
                .map(|(&place, _)| segments.entries[place])
                .collect(),
            looked_at: Arc::clone(&self.looked_at),
        })
    }
}

/// Reads each state of `snapshot` that `besides` does not accept and that
/// `facts` have no answer for, and keeps the answer. One state is held at a
/// time. Returns `false` when `go_on` said to stop, which it is asked before
/// each state; the answers so far stay, so the next call goes on from there.
pub(super) fn fill(
    facts: &FactStore,
    family: &Path,
    snapshot: &Snapshot,
    units: &mut Units<'_>,
    vectors: Option<&VectorPlace<'_, '_>>,
    max_indexed_len: u64,
    besides: &dyn Fn(CheckoutId) -> bool,
    go_on: &mut dyn FnMut() -> Result<bool, DataError>,
) -> Result<bool, DataError> {
    facts.keep_named(family, snapshot.manifest());
    for state_ref in snapshot.manifest().checkouts() {
        if besides(state_ref.checkout) {
            continue;
        }
        match facts.get(family, state_ref) {
            Some(Fact::Unreadable) => continue,
            Some(Fact::Reads(known)) if known.stand(snapshot.manifest()) => {
                // The file lengths agree; the numbering has to as well.
                if reads_of(&known, units)?.is_some() {
                    continue;
                }
            }
            _ => {}
        }
        if !go_on()? {
            return Ok(false);
        }
        let Some((state, graph)) = facts.read_state(snapshot, state_ref)? else {
            facts.put(family, *state_ref, Fact::Unreadable);
            continue;
        };
        let mut read = units.facts_of(&state, graph, max_indexed_len)?;
        if let Some(vectors) = vectors {
            read.vectors = Some(vectors.read_by(&state, units.segments())?);
        }
        facts.put(family, *state_ref, Fact::Reads(Arc::new(read)));
    }
    Ok(true)
}

/// What a publication leaves out of the next generation.
#[derive(Default)]
pub(super) struct Unneeded {
    /// Segments no checkout reads any more.
    pub(super) segments: Vec<SegmentId>,
    /// Other checkouts of the family whose folder is gone.
    pub(super) checkouts: Vec<CheckoutId>,
}

/// What a checkout reads once its publication is installed.
pub(super) struct Reading {
    pub(super) unneeded: Unneeded,
    pub(super) facts: Arc<StateFacts>,
    /// The segments it reads from.
    pub(super) segments: usize,
    /// Those of them that nobody else reads from.
    pub(super) own_segments: usize,
}

impl Checkout {
    /// Learns what the other checkouts of `snapshot` than `besides` read,
    /// reading the states nobody has read yet.
    pub(super) fn fill_others(
        &self,
        snapshot: &Snapshot,
        besides: CheckoutId,
    ) -> Result<(), DataError> {
        let segments = OpenSegments::of(snapshot, &self.layer.cache)?;
        let mut units = Units::open(&segments)?;
        self.fill_others_from(snapshot, &mut units, besides)
    }

    fn fill_others_from(
        &self,
        snapshot: &Snapshot,
        units: &mut Units<'_>,
        besides: CheckoutId,
    ) -> Result<(), DataError> {
        fill(
            &self.layer.facts,
            self.family.dir(),
            snapshot,
            units,
            None,
            self.layer.policy.max_indexed_len,
            &|checkout| checkout == besides,
            &mut || checkpoint().map(|()| true),
        )
        .map(|_| ())
    }

    /// Of `wanted`, units that `besides` is about to write, those the other
    /// checkouts read, each with the segment they read it from. Nothing when
    /// another checkout's state cannot be read, since that state could read
    /// anything.
    pub(super) fn read_by_others(
        &self,
        snapshot: &Snapshot,
        besides: CheckoutId,
        wanted: impl IntoIterator<Item = ReadUnit>,
    ) -> Result<family_units::SharedWith, DataError> {
        let mut shared = family_units::SharedWith::default();
        let segments = OpenSegments::of(snapshot, &self.layer.cache)?;
        let mut units = Units::open(&segments)?;
        self.fill_others_from(snapshot, &mut units, besides)?;
        let others = Readers::of(
            &self.layer.facts,
            self.family.dir(),
            snapshot,
            &units,
            &Asked {
                besides: &|checkout| checkout == besides,
                leave_out_gone: true,
            },
        )?;
        if others.known != Known::All {
            return Ok(shared);
        }
        let places = (0..segments.entries.len())
            .rev()
            .filter_map(|place| Some((place, others.units(place)?, units.sections(place)?)))
            .collect::<Vec<_>>();
        for unit in wanted {
            let plane = family_units::plane(unit);
            for (place, read, sections) in &places {
                let Some(number) = sections.find(unit)? else {
                    continue;
                };
                if !read.contains(plane, number) {
                    continue;
                }
                if plane != 0 || units.is_indexed((*place, number))? {
                    shared.insert(unit, *place);
                }
                break;
            }
        }
        Ok(shared)
    }

    /// Of `wanted`, the units a publication of changes need not store,
    /// because a segment of `snapshot` holds them.
    pub(super) fn stored_units(
        &self,
        snapshot: &Snapshot,
        wanted: &[ReadUnit],
    ) -> Result<family_units::SharedWith, DataError> {
        let segments = OpenSegments::of(snapshot, &self.layer.cache)?;
        Units::open(&segments)?.stored(wanted.iter().copied())
    }

    /// What `checkout` reads once `state` is its state and the segments
    /// `staged`, which `session` finished, have joined those of `snapshot`;
    /// and what the publication that does so can leave out. `graph` says whose
    /// call graph the state names.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reading_after(
        &self,
        session: &WriteSession<'_>,
        snapshot: &Snapshot,
        staged: &[SegmentId],
        checkout: CheckoutId,
        state: &CheckoutState,
        graph: Graph,
    ) -> Result<Reading, DataError> {
        let mut segments = OpenSegments::of(snapshot, &self.layer.cache)?;
        let published = segments.entries.len();
        segments.add_staged(session, staged, &self.layer.cache)?;
        let mut units = Units::open(&segments)?;
        let facts = units.facts_of(state, graph, self.layer.policy.max_indexed_len)?;
        let others = Readers::of(
            &self.layer.facts,
            self.family.dir(),
            snapshot,
            &units,
            &Asked {
                besides: &|other| other == checkout,
                leave_out_gone: true,
            },
        )?;
        let read = places_read(&facts, &units)?.expect("facts made from these segments name them");
        let unread = match others.known {
            // Vectors reach a checkout after its state was published, and a
            // change not published yet may need them, so only the storage
            // upkeep decides about the segments that hold them.
            Known::All => (0..published)
                .filter(|place| {
                    !read.contains(place) && !others.reads(*place) && !segments.has_vectors(*place)
                })
                .map(|place| segments.entries[place].id)
                .collect(),
            Known::Some | Known::Never => Vec::new(),
        };
        Ok(Reading {
            segments: read.len(),
            own_segments: match others.known {
                Known::All => read.iter().filter(|place| !others.reads(**place)).count(),
                // Somebody may read any of them, for all that is known now.
                Known::Some => 0,
                // That would be so for as long as the damaged state is there,
                // and this checkout would never be folded.
                Known::Never => read.len(),
            },
            unneeded: Unneeded {
                segments: unread,
                checkouts: others.gone,
            },
            facts: Arc::new(facts),
        })
    }

    /// Keeps what `state`, just published, reads.
    pub(super) fn note_facts(&self, state: StateRef, facts: Arc<StateFacts>) {
        self.layer
            .facts
            .put(self.family.dir(), state, Fact::Reads(facts));
    }
}
