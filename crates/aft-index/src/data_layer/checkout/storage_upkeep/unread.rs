//! Finds the segments of a family that nobody reads any more.
//!
//! What each checkout reads is learned once and kept (see
//! [`state_facts`](super::super::state_facts)), so a pass that runs out of
//! time loses nothing: the next one reads the states that are left.

use super::*;
use crate::data_layer::vectors::{self, VectorReach};
use family_units::{OpenSegments, UnitBits, Units, PLANES};
use other_readers::{fill, Asked, Known, Readers, VectorPlace};
use state_facts::{Fact, StateFacts};

/// One family as a pass looks at it.
pub(super) struct Family<'a> {
    pub(super) layer: &'a DataLayer,
    pub(super) dir: &'a Path,
    pub(super) snapshot: &'a Snapshot,
    pub(super) stop: &'a dyn Fn() -> bool,
}

/// What a pass found out about the segments of a family.
pub(super) enum Unread {
    /// The pass was stopped before it knew.
    Stopped,
    Found {
        segments: Vec<SegmentId>,
        /// When the answer may change although nothing is published: a
        /// segment of vectors gets old enough to go. In milliseconds since
        /// the Unix epoch.
        look_again_at: Option<u64>,
        /// Nothing that stays is left to find out.
        settled: bool,
    },
}

impl<'a> Family<'a> {
    fn facts(&self, state: &StateRef) -> Option<Fact> {
        self.layer.facts.get(self.dir, state)
    }

    fn put(&self, state: StateRef, facts: StateFacts) {
        self.layer
            .facts
            .put(self.dir, state, Fact::Reads(Arc::new(facts)));
    }

    /// Reads the states nothing is known about, one after another. `false`
    /// when the pass was stopped first.
    pub(super) fn learn(&self, cache: &Arc<BlockCache>) -> Result<bool, DataError> {
        let manifest = self.snapshot.manifest();
        self.layer.facts.keep_named(self.dir, manifest);
        let known = manifest
            .checkouts()
            .iter()
            .all(|state| match self.facts(state) {
                Some(Fact::Reads(facts)) => facts.stand(manifest),
                Some(Fact::Unreadable) => true,
                None => false,
            });
        if known {
            return Ok(true);
        }
        let segments = OpenSegments::of(self.snapshot, cache)?;
        let mut units = Units::open(&segments)?;
        let places = vector_places(&segments);
        // While a state is at hand, its vectors are looked up too, or it
        // would have to be read again for them.
        let reach = open_reach(&segments, &places)?;
        let vectors = (!places.is_empty()).then(|| VectorPlace {
            reach: &reach,
            places: &places,
            looked_at: places
                .iter()
                .map(|&place| segments.entries[place].id)
                .collect(),
        });
        fill(
            &self.layer.facts,
            self.dir,
            self.snapshot,
            &mut units,
            vectors.as_ref(),
            self.layer.policy.max_indexed_len,
            &|_| false,
            &mut || Ok(!(self.stop)()),
        )
    }

    /// The segments nobody reads once `retiring` left the family. Everything
    /// else a publication would retire by is known from [`Self::learn`],
    /// which has to come first.
    pub(super) fn unread(
        &self,
        retiring: &[Retiring],
        limits: clean::Limits,
        cache: &Arc<BlockCache>,
    ) -> Result<Unread, DataError> {
        let nothing = |settled| Unread::Found {
            segments: Vec::new(),
            look_again_at: None,
            settled,
        };
        let segments = OpenSegments::of(self.snapshot, cache)?;
        let mut units = Units::open(&segments)?;
        let leaves = |checkout| {
            retiring
                .iter()
                .any(|retiring| retiring.state.checkout == checkout)
        };
        let mut readers = self.readers(&units, &leaves)?;
        match readers.known {
            Known::All => {}
            // A state this build cannot read could need any segment.
            Known::Never => return Ok(nothing(true)),
            // What was known of a state is about other segments than these:
            // the family was removed and started again. The next pass reads
            // it anew.
            Known::Some => {
                self.layer.facts.forget(self.dir);
                return Ok(nothing(false));
            }
        }
        match self.move_to_newer(&segments, &mut units, &readers, &leaves, limits)? {
            None => return Ok(Unread::Stopped),
            Some(false) => {}
            Some(true) => readers = self.readers(&units, &leaves)?,
        }
        let Some((vectors, look_again_at)) = self.unread_vectors(&segments, &leaves)? else {
            return Ok(Unread::Stopped);
        };
        Ok(Unread::Found {
            segments: (0..segments.entries.len())
                // What a damaged segment holds is unknown, so somebody may
                // miss a unit of it without the facts saying so.
                .filter(|place| !readers.reads(*place) && units.sections(*place).is_some())
                .filter(|place| !segments.has_vectors(*place) || vectors.contains(place))
                .map(|place| segments.entries[place].id)
                .collect(),
            look_again_at,
            settled: true,
        })
    }

    fn readers(
        &self,
        units: &Units<'_>,
        besides: &dyn Fn(CheckoutId) -> bool,
    ) -> Result<Readers, DataError> {
        Readers::of(
            &self.layer.facts,
            self.dir,
            self.snapshot,
            units,
            &Asked {
                besides,
                // The pass decided which of them leave; the others are in use
                // although their folder cannot be found.
                leave_out_gone: false,
            },
        )
    }

    /// Lets states read units from a newer segment that stays anyway, where
    /// that gives back the older copy. `Some(true)` when one did, `None` when
    /// the pass was stopped.
    ///
    /// A whole build, a fold or a restored call graph writes units that
    /// others read elsewhere. Their facts go on naming the older copy, which
    /// is right, but keeps both. A state whose units were copied is read
    /// again and then takes each unit from the newest segment that stays, as
    /// its readers do. That costs a read of the state, so it is only done
    /// where a segment loses its last reader or becomes worth cleaning.
    fn move_to_newer(
        &self,
        segments: &OpenSegments,
        units: &mut Units<'_>,
        readers: &Readers,
        besides: &dyn Fn(CheckoutId) -> bool,
        limits: clean::Limits,
    ) -> Result<Option<bool>, DataError> {
        let staying = (0..segments.entries.len())
            .filter(|place| readers.units(*place).is_some())
            .collect::<Vec<_>>();
        let Some(copied) = self.copied(units, readers, &staying)? else {
            return Ok(None);
        };
        let cleans = clean::could_free_enough(self.snapshot, limits);
        let worthwhile = copied
            .into_iter()
            .filter(|(place, copied)| {
                let read = readers.units(*place).expect("only what is read is copied");
                let left = read.without(copied);
                if left.is_empty() {
                    return true;
                }
                let segment = segments.opened[*place].as_deref().expect("it is read");
                let len = segments.entries[*place].len;
                let live = clean::units::estimate(segment, left.held(), left.counts());
                cleans
                    && len >= limits.min_segment
                    && clean::units::can_rewrite(segment)
                    && live < len.saturating_sub(live)
            })
            .collect::<HashMap<_, _>>();
        if worthwhile.is_empty() {
            return Ok(Some(false));
        }
        let mut newest = Units::open_among(segments, |place| staying.contains(&place))?;
        for state_ref in self.snapshot.manifest().checkouts() {
            if besides(state_ref.checkout) {
                continue;
            }
            let Some(Fact::Reads(known)) = self.facts(state_ref) else {
                continue;
            };
            let moves = known.reads.iter().any(|read| {
                segments
                    .place(read.segment())
                    .and_then(|place| {
                        let copied = worthwhile.get(&place)?;
                        let read = read.units_in(&segments.entries[place], copied.held())?;
                        Some(read.meets(copied))
                    })
                    .unwrap_or(false)
            });
            if !moves {
                continue;
            }
            if (self.stop)() {
                return Ok(None);
            }
            let Some((state, graph)) = self.layer.facts.read_state(self.snapshot, state_ref)?
            else {
                continue;
            };
            let mut facts = newest.facts_of(&state, graph, self.layer.policy.max_indexed_len)?;
            facts.vectors = known.vectors.clone();
            self.put(*state_ref, facts);
        }
        Ok(Some(true))
    }

    /// Of the units read from each segment at `staying`, by place, those that
    /// a newer one of these segments holds as well. `None` when the pass was
    /// stopped.
    fn copied(
        &self,
        units: &Units<'_>,
        readers: &Readers,
        staying: &[usize],
    ) -> Result<Option<HashMap<usize, UnitBits>>, DataError> {
        use std::cmp::Reverse;
        use std::collections::BinaryHeap;
        let mut copied = HashMap::new();
        for plane in 0..PLANES {
            // Every segment lists its units by key, so one walk over all the
            // lists finds the keys that are in several.
            let mut next = BinaryHeap::new();
            let push = |next: &mut BinaryHeap<_>, place: usize, number: u32| {
                let sections = units.sections(place).expect("what is read is open");
                if number < sections.held()[plane] {
                    next.push(Reverse((
                        sections.key(plane, number)?,
                        Reverse(place),
                        number,
                    )));
                }
                Ok::<_, DataError>(())
            };
            for &place in staying {
                push(&mut next, place, 0)?;
            }
            let mut newest = None;
            let mut walked = 0_usize;
            while let Some(Reverse((key, Reverse(place), number))) = next.pop() {
                walked += 1;
                if walked.is_multiple_of(4096) && (self.stop)() {
                    return Ok(None);
                }
                push(&mut next, place, number + 1)?;
                // The newest holder of a key comes first.
                match newest {
                    Some((known, newer)) if known == key => {
                        let read = readers.units(place).expect("it stays because it is read");
                        // A text without an index is no copy of one with it.
                        if read.contains(plane, number)
                            && (plane != 0
                                || units.is_indexed(newer)?
                                || !units.is_indexed((place, number))?)
                        {
                            copied
                                .entry(place)
                                .or_insert_with(|| UnitBits::none_of(read.held()))
                                .insert(plane, number);
                        }
                    }
                    _ => newest = Some((key, (place, number))),
                }
            }
        }
        Ok(Some(copied))
    }

    /// The places of the segments with vectors that nobody needs, by the rule
    /// of [`VectorReach`] over every state of the family and those of the
    /// checkouts bound in this process, whose changes not yet published read
    /// vectors no published state names; and when a young one gets old
    /// enough to ask again. `None` when the pass was stopped.
    ///
    /// Vectors are published without a state, so a state may need a segment
    /// newer than what is known of it. But one reader is enough for a segment
    /// to stay, and mostly one is known. Only a segment without any makes the
    /// pass read the states that were not asked about it.
    fn unread_vectors(
        &self,
        segments: &OpenSegments,
        besides: &dyn Fn(CheckoutId) -> bool,
    ) -> Result<Option<(HashSet<usize>, Option<u64>)>, DataError> {
        let now = vectors::merge_now_ms();
        let places = vector_places(segments);
        let mut unread = places.iter().copied().collect::<HashSet<_>>();
        let manifest = self.snapshot.manifest();
        let read = |unread: &mut HashSet<usize>, read: &state_facts::VectorsRead| {
            for entry in &read.reads {
                if let Some(place) = segments.place(entry.id) {
                    unread.remove(&place);
                }
            }
        };
        let states = || {
            manifest
                .checkouts()
                .iter()
                .filter(|state| !besides(state.checkout))
        };
        for state in states() {
            if let Some(Fact::Reads(facts)) = self.facts(state) {
                if let Some(vectors) = &facts.vectors {
                    read(&mut unread, vectors);
                }
            }
        }
        let mut look_again_at = None;
        unread.retain(|&place| {
            let segment = segments.opened[place].as_deref().expect("it has vectors");
            let old_at = vectors::old_at(segment);
            let old = old_at <= now;
            if !old {
                look_again_at = Some(look_again_at.map_or(old_at, |at: u64| at.min(old_at)));
            }
            old
        });
        if unread.is_empty() {
            return Ok(Some((unread, look_again_at)));
        }
        let reach = open_reach(segments, &places)?;
        let mut needed = (0..places.len())
            .map(|position| reach.is_young(position))
            .collect::<Vec<_>>();
        let mut asked = HashSet::new();
        for state in self.layer.bound_states(self.dir) {
            reach.mark(&state, &mut asked, &mut needed)?;
        }
        for (place, needed) in places.iter().zip(needed) {
            if needed {
                unread.remove(place);
            }
        }
        let vectors = VectorPlace {
            reach: &reach,
            places: &places,
            looked_at: places
                .iter()
                .map(|&place| segments.entries[place].id)
                .collect(),
        };
        for state_ref in states() {
            if unread.is_empty() {
                break;
            }
            let Some(Fact::Reads(known)) = self.facts(state_ref) else {
                continue;
            };
            let asked = known.vectors.as_ref().is_some_and(|read| {
                read.stands(manifest)
                    && unread
                        .iter()
                        .all(|place| read.looked_at.contains(&segments.entries[*place].id))
            });
            if asked {
                continue;
            }
            if (self.stop)() {
                return Ok(None);
            }
            let Some((state, _)) = self.layer.facts.read_state(self.snapshot, state_ref)? else {
                // It could be read when its other units were looked up.
                return Ok(Some((HashSet::new(), look_again_at)));
            };
            let now_read = vectors.read_by(&state, segments)?;
            read(&mut unread, &now_read);
            self.put(
                *state_ref,
                StateFacts {
                    vectors: Some(now_read),
                    ..(*known).clone()
                },
            );
        }
        Ok(Some((unread, look_again_at)))
    }
}

fn vector_places(segments: &OpenSegments) -> Vec<usize> {
    (0..segments.entries.len())
        .filter(|place| segments.has_vectors(*place))
        .collect()
}

fn open_reach<'s>(
    segments: &'s OpenSegments,
    places: &[usize],
) -> Result<VectorReach<'s>, DataError> {
    VectorReach::open(
        places
            .iter()
            .map(|&place| segments.opened[place].as_deref().expect("it has vectors")),
        vectors::merge_now_ms(),
    )
}
