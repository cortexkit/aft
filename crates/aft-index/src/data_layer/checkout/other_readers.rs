//! What the family's other checkouts read, and which segments nobody reads
//! any more.
//!
//! Reading and decoding the state of every other checkout, and looking up
//! every unit each of them names, costs time for each checkout of the
//! repository, however small the publication. A publication of changes needs
//! that answer three times: to leave out what others already store, to retire
//! what nobody reads, and to count the segments only this checkout reads. It
//! works the answer out once, as [`OtherReaders`], before it takes the store's
//! writer. No generation can appear while it holds that; if one appeared just
//! before, it works the answer out again.

use super::*;

/// The family's other checkouts in one generation, and what they read.
pub(super) struct OtherReaders {
    states: Vec<CheckoutState>,
    /// Checkouts whose folder is gone.
    gone: Vec<CheckoutId>,
    /// `None` when one of the states cannot be read: it could read anything.
    read: Option<ReadByOthers>,
    /// By place in the manifest: another checkout reads from the segment.
    pub(super) needed: Vec<bool>,
    /// The segments marked in `needed`.
    read_segments: HashSet<SegmentId>,
    /// Units the others name that no segment holds (see
    /// [`SegmentsRead::unheld`]). A segment written since may hold one, and
    /// then they read from it.
    unheld: HashSet<ReadUnit>,
}

impl OtherReaders {
    /// The units the others read, each with the segment they read it from;
    /// `None` when that cannot be known.
    pub(super) fn units(&self) -> Option<&ReadByOthers> {
        self.read.as_ref()
    }

    /// Packs the fragments of `sections` that a publication has to store,
    /// since no other checkout reads them.
    pub(super) fn pack_unread(&self, sections: &mut SectionsWriter<'_>) {
        sections.pack(|key| match &self.read {
            Some(read) => read.holder(ReadUnit::Fragment(key)).is_none(),
            None => true,
        });
    }

    /// Whether `segment` holds a unit the others name that no segment held
    /// when this was worked out.
    fn may_read(&self, segment: &Segment) -> Result<bool, DataError> {
        let text = TextSegment::open(segment).map_err(DataError::store)?;
        let text = TextLocator::build(text.as_slice()).map_err(DataError::store)?;
        let content = ContentSegment::open(segment).map_err(DataError::store)?;
        let graph = GraphSegment::open(segment).map_err(DataError::store)?;
        for unit in &self.unheld {
            let held = match *unit {
                ReadUnit::Text(key) => text.get(key).is_some(),
                ReadUnit::Record(key) => match &content {
                    Some(content) => content.find(key).map_err(DataError::store)?.is_some(),
                    None => false,
                },
                ReadUnit::Fragment(key) => match &graph {
                    Some(graph) => graph.find(key).map_err(DataError::store)?.is_some(),
                    None => false,
                },
            };
            if held {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

pub(super) struct Unneeded {
    /// Segments no checkout reads any more.
    pub(super) segments: Vec<SegmentId>,
    /// Other checkouts of the family whose folder is gone.
    pub(super) checkouts: Vec<CheckoutId>,
}

impl Checkout {
    /// The states of the family's other checkouts in `snapshot`, apart from
    /// those whose folder is gone, which are listed by id.
    pub(super) fn other_states(&self, snapshot: &Snapshot) -> Result<OtherStates, DataError> {
        self.states_besides(snapshot, self.checkout)
    }

    /// [`Self::other_states`]: every checkout's state in `snapshot` but
    /// that of `besides`.
    fn states_besides(
        &self,
        snapshot: &Snapshot,
        besides: CheckoutId,
    ) -> Result<OtherStates, DataError> {
        let mut states = Vec::new();
        let mut ids = Vec::new();
        let mut gone = Vec::new();
        for state_ref in snapshot.manifest().checkouts() {
            if state_ref.checkout == besides {
                continue;
            }
            #[cfg(test)]
            publication_tests::note_state_decode();
            match snapshot.checkout_state(state_ref.checkout) {
                Ok(Some(state)) if state.root().is_some_and(folder_is_gone) => {
                    gone.push(state_ref.checkout);
                }
                Ok(Some(state)) => {
                    states.push(state);
                    ids.push(state_ref.checkout);
                }
                Ok(None) => {}
                // A state this build cannot read: an older format version,
                // or damaged. One a newer build wrote is not among them: it
                // fails the build with its refusal, so nothing is written,
                // retired or reclaimed over it.
                Err(error) if error.is_unusable_file() => {
                    return Ok(OtherStates::Unreadable { gone });
                }
                Err(error) => return Err(DataError::store(error)),
            }
        }
        Ok(OtherStates::Read { states, ids, gone })
    }

    /// Reads every other checkout's state in `snapshot` once, and looks up
    /// what each reads.
    pub(super) fn other_readers(&self, snapshot: &Snapshot) -> Result<OtherReaders, DataError> {
        self.readers_besides(snapshot, self.checkout)
    }

    fn readers_besides(
        &self,
        snapshot: &Snapshot,
        besides: CheckoutId,
    ) -> Result<OtherReaders, DataError> {
        let mut others = OtherReaders {
            states: Vec::new(),
            gone: Vec::new(),
            read: None,
            needed: vec![false; snapshot.manifest().segments().len()],
            read_segments: HashSet::new(),
            unheld: HashSet::new(),
        };
        match self.states_besides(snapshot, besides)? {
            OtherStates::Read { states, gone, .. } => {
                others.states = states;
                others.gone = gone;
            }
            OtherStates::Unreadable { gone } => {
                others.gone = gone;
                return Ok(others);
            }
        }
        let mut units = ReadByOthers::default();
        if !others.states.is_empty() {
            let states = others.states.iter().collect::<Vec<_>>();
            let read =
                self.segments_read_noting(snapshot, &states, |_, unit, holder| match unit {
                    ReadUnit::Text(key) => {
                        units.text.insert(key, holder);
                    }
                    ReadUnit::Record(key) => {
                        units.records.insert(key, holder);
                    }
                    ReadUnit::Fragment(key) => {
                        units.fragments.insert(key, holder);
                    }
                })?;
            others.read_segments = read
                .entries
                .iter()
                .zip(&read.needed)
                .filter(|(_, needed)| **needed)
                .map(|(entry, _)| entry.id)
                .collect();
            others.needed = read.needed;
            others.unheld = read.unheld;
        }
        others.read = Some(units);
        Ok(others)
    }

    /// The units the family's other checkouts read, each with the segment
    /// they read it from; `None` when another checkout's state cannot be
    /// read, since that state could read anything.
    pub(super) fn read_by_others(
        &self,
        snapshot: &Snapshot,
    ) -> Result<Option<ReadByOthers>, DataError> {
        self.read_by_others_than(snapshot, self.checkout)
    }

    /// [`Self::read_by_others`] for the checkouts other than `besides`.
    pub(super) fn read_by_others_than(
        &self,
        snapshot: &Snapshot,
        besides: CheckoutId,
    ) -> Result<Option<ReadByOthers>, DataError> {
        Ok(self.readers_besides(snapshot, besides)?.read)
    }

    /// By place in the manifest of `snapshot`, which segments the others
    /// read, for a publication that added `segment` to the generation
    /// `others` was worked out in. A segment `others` reads is never
    /// retired, and `segment` left out every unit they already read, so the
    /// answer is the one already known, unless another writer has published
    /// since `published`, or `segment` holds a unit the others were missing.
    /// Then their states are read again. When their states cannot be read,
    /// no segment counts as theirs.
    pub(super) fn read_by_others_after(
        &self,
        snapshot: &Snapshot,
        published: aft_store::ids::Generation,
        segment: SegmentId,
        others: &OtherReaders,
    ) -> Result<Vec<bool>, DataError> {
        let known = snapshot.generation() == published
            && (others.unheld.is_empty() || {
                let written = snapshot
                    .open_shared_segment(segment, &known_sections(), &self.layer.cache)
                    .map_err(DataError::store)?;
                !others.may_read(&written)?
            });
        if !known {
            return Ok(self.other_readers(snapshot)?.needed);
        }
        Ok(snapshot
            .manifest()
            .segments()
            .iter()
            .map(|entry| others.read_segments.contains(&entry.id))
            .collect())
    }

    /// Segments of the current generation that no other checkout's state
    /// reads (see [`Self::segments_read_by`]), nor `own`, the state this
    /// publication publishes, when `own_reads` says it reads from them.
    /// A build's new segment holds everything its state needs that other
    /// checkouts do not already read, so a build passes `false`; a
    /// publication of changes holds only what changed, so its state keeps
    /// reading the rest from older segments. A unit only the new segment
    /// holds counts as found nowhere, so it keeps any segment this build
    /// cannot read; a unit the new segment holds again keeps its older
    /// holder for one more publication. Vector segments follow their own
    /// rule ([`super::super::vectors::needed_vector_segments`]), over every
    /// other checkout's state and `own`, since no new segment holds vectors.
    pub(super) fn unneeded(
        &self,
        own: &CheckoutState,
        own_reads: bool,
        bound: &[CheckoutState],
    ) -> Result<Unneeded, DataError> {
        self.unneeded_besides(self.checkout, own, own_reads, bound)
    }

    /// [`Self::unneeded`] for a publication of checkout `besides` with the
    /// state `own`, which may be another checkout of the family than this
    /// one (a fold on its behalf). The vector rule also keeps what the
    /// states of `bound` read: checkouts bound in this process, whose
    /// changes not yet published read vectors no published state names.
    pub(super) fn unneeded_besides(
        &self,
        besides: CheckoutId,
        own: &CheckoutState,
        own_reads: bool,
        bound: &[CheckoutState],
    ) -> Result<Unneeded, DataError> {
        let snapshot = self.family.snapshot().map_err(DataError::store)?;
        let (states, gone) = match self.states_besides(&snapshot, besides)? {
            OtherStates::Read { states, gone, .. } => (states, gone),
            // A state this build cannot read could need any segment.
            OtherStates::Unreadable { gone } => {
                return Ok(Unneeded {
                    segments: Vec::new(),
                    checkouts: gone,
                });
            }
        };
        let mut readers = states.iter().collect::<Vec<_>>();
        if own_reads {
            readers.push(own);
        }
        let read = self.segments_read_by(&snapshot, &readers)?;
        if !own_reads {
            readers.push(own);
        }
        readers.extend(bound);
        Self::retired(read, &readers, gone)
    }

    /// [`Self::unneeded`], with `own_reads`, over what `others` already
    /// found in `snapshot`, the generation the publication replaces.
    pub(super) fn unneeded_with(
        &self,
        snapshot: &Snapshot,
        others: &OtherReaders,
        own: &CheckoutState,
        bound: &[CheckoutState],
    ) -> Result<Unneeded, DataError> {
        if others.read.is_none() {
            return Ok(Unneeded {
                segments: Vec::new(),
                checkouts: others.gone.clone(),
            });
        }
        // A segment is read when any state reads from it, so the segments
        // `own` reads complete those already found for the others.
        let mut read = self.segments_read_by(snapshot, &[own])?;
        for (needed, other) in read.needed.iter_mut().zip(&others.needed) {
            *needed |= other;
        }
        let readers = others
            .states
            .iter()
            .chain([own])
            .chain(bound)
            .collect::<Vec<_>>();
        Self::retired(read, &readers, others.gone.clone())
    }

    /// The segments `read` leaves unmarked that hold no vectors `readers`
    /// need, and the checkouts `gone`.
    pub(super) fn retired(
        read: SegmentsRead,
        readers: &[&CheckoutState],
        gone: Vec<CheckoutId>,
    ) -> Result<Unneeded, DataError> {
        let mut needed = read.needed;
        let usable = read
            .usable
            .iter()
            .map(|&index| {
                read.opened[index]
                    .as_deref()
                    .expect("usable segments are open")
            })
            .collect::<Vec<_>>();
        for (&index, vectors) in
            read.usable
                .iter()
                .zip(super::super::vectors::needed_vector_segments(
                    &usable,
                    readers,
                    super::super::vectors::unix_ms(),
                )?)
        {
            needed[index] |= vectors;
        }
        Ok(Unneeded {
            segments: read
                .entries
                .iter()
                .zip(needed)
                .filter(|(_, needed)| !needed)
                .map(|(entry, _)| entry.id)
                .collect(),
            checkouts: gone,
        })
    }
}
