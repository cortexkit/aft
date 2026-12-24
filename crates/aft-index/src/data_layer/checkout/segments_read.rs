//! Which segments of a generation a checkout's state reads from.

use super::*;

/// What [`Checkout::segments_read_by`] found in one generation.
pub(super) struct SegmentsRead {
    pub(super) entries: Vec<aft_store::family::SegmentEntry>,
    /// Each segment by its place in the manifest; `None` when this build
    /// cannot use it.
    pub(super) opened: Vec<Option<Arc<Segment>>>,
    /// The places of the segments in `opened` that are open.
    pub(super) usable: Vec<usize>,
    /// By place in the manifest: some given state reads from it.
    pub(super) needed: Vec<bool>,
    /// Units the given states name that no segment in `opened` holds. A text
    /// that is stored without an index counts as one.
    pub(super) unheld: HashSet<ReadUnit>,
}

impl Checkout {
    /// [`read_noting`] for `states` of this checkout's family, reading
    /// through the block cache every checkout shares.
    pub(super) fn segments_read_by(
        &self,
        snapshot: &Snapshot,
        states: &[&CheckoutState],
    ) -> Result<SegmentsRead, DataError> {
        self.segments_read_noting(snapshot, states, |_, _, _| {})
    }

    /// [`Self::segments_read_by`], calling `note` as [`read_noting`] does.
    pub(super) fn segments_read_noting(
        &self,
        snapshot: &Snapshot,
        states: &[&CheckoutState],
        note: impl FnMut(usize, ReadUnit, usize),
    ) -> Result<SegmentsRead, DataError> {
        let max_indexed_len = self.layer.policy.max_indexed_len;
        read_noting(snapshot, &self.layer.cache, max_indexed_len, states, note)
    }
}

/// For each segment of `snapshot`, in manifest order, whether a member
/// of `states` reads a text unit, content record or call-graph fragment
/// from it. For each one a member needs, readers take the newest
/// segment that holds it, so only that segment is marked. A member that
/// needs something no usable segment holds may find it in one this
/// build cannot read (an older format version, or damaged), so then
/// every such segment is marked too. A segment a newer build wrote fails
/// the call with its refusal instead: none is ever left unmarked.
///
/// `note` is called with each unit a member reads: the member's place in
/// `states`, the unit, and the place in the manifest of the segment it
/// reads it from. `max_indexed_len` is the length above which a text is
/// not indexed.
pub(super) fn read_noting(
    snapshot: &Snapshot,
    cache: &Arc<BlockCache>,
    max_indexed_len: u64,
    states: &[&CheckoutState],
    mut note: impl FnMut(usize, ReadUnit, usize),
) -> Result<SegmentsRead, DataError> {
    let known = known_sections();
    let entries = snapshot.manifest().segments().to_vec();
    // Each segment this build can use, by its place in the manifest;
    // `None` for one it cannot.
    let mut opened = Vec::with_capacity(entries.len());
    for entry in &entries {
        match snapshot.open_shared_segment(entry.id, &known, cache) {
            Ok(segment) => opened.push(Some(segment)),
            Err(error) if error.is_unusable_file() => opened.push(None),
            Err(error) => return Err(DataError::store(error)),
        }
    }
    let usable = (0..opened.len())
        .filter(|&index| opened[index].is_some())
        .collect::<Vec<_>>();
    let mut needed = vec![false; entries.len()];
    let mut unheld = HashSet::new();
    {
        let segment = |index: usize| opened[index].as_ref().expect("usable segments are open");
        // TextLocator numbers only the segments that have a text
        // section, so keep each one's place in the manifest beside it.
        let mut text_index = Vec::new();
        let mut texts = Vec::new();
        for &index in &usable {
            if let Some(text) = TextSegment::open(segment(index)).map_err(DataError::store)? {
                text_index.push(index);
                texts.push(text);
            }
        }
        let contents = usable
            .iter()
            .map(|&index| ContentSegment::open(segment(index)).map_err(DataError::store))
            .collect::<Result<Vec<_>, _>>()?;
        let graphs = usable
            .iter()
            .map(|&index| GraphSegment::open(segment(index)).map_err(DataError::store))
            .collect::<Result<Vec<_>, _>>()?;
        let locator = TextLocator::build(&texts).map_err(DataError::store)?;
        // Sibling worktrees usually name the same units. Their newest
        // holders depend only on this snapshot, not on the member asking.
        // Cache misses too, so absent units keep the same unusable-segment
        // fallback without searching every table again for every sibling.
        let mut record_holders = HashMap::new();
        let mut fragment_holders = HashMap::new();
        let reuse = states.len() > 1;
        #[cfg(test)]
        let reuse = reuse && publication_tests::reuse_lookups();
        let mut needs_unusable = false;
        for (member, state) in states.iter().enumerate() {
            for (position, record) in state.paths().iter().enumerate() {
                match locator.get(record.content) {
                    Some(Located::Indexed { segment, .. }) => {
                        let holder = text_index[segment as usize];
                        needed[holder] = true;
                        note(member, ReadUnit::Text(record.content), holder);
                    }
                    located => {
                        unheld.insert(ReadUnit::Text(record.content));
                        needs_unusable |= located.is_none()
                            && record.kind == PathKind::Text
                            && record.stat.size <= max_indexed_len;
                    }
                }
                if !record.language.is_empty() {
                    let key =
                        crate::data_layer::content::record_key(record.content, &record.language);
                    let holder = if reuse {
                        *match record_holders.entry(key) {
                            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                entry.insert(newest_holder(&contents, |content| content.find(key))?)
                            }
                        }
                    } else {
                        newest_holder(&contents, |content| content.find(key))?
                    };
                    match holder {
                        Some(holder) => {
                            needed[usable[holder]] = true;
                            note(member, ReadUnit::Record(key), usable[holder]);
                        }
                        None => {
                            unheld.insert(ReadUnit::Record(key));
                            needs_unusable = true;
                        }
                    }
                }
                if let Some(fragment) = state.fragment(position) {
                    let key = FragmentKey::from_digest(fragment);
                    let holder = if reuse {
                        *match fragment_holders.entry(key) {
                            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                entry.insert(newest_holder(&graphs, |graph| graph.find(key))?)
                            }
                        }
                    } else {
                        newest_holder(&graphs, |graph| graph.find(key))?
                    };
                    match holder {
                        Some(holder) => {
                            needed[usable[holder]] = true;
                            note(member, ReadUnit::Fragment(key), usable[holder]);
                        }
                        None => {
                            unheld.insert(ReadUnit::Fragment(key));
                            needs_unusable = true;
                        }
                    }
                }
            }
        }
        if needs_unusable {
            for (index, segment) in opened.iter().enumerate() {
                if segment.is_none() {
                    needed[index] = true;
                }
            }
        }
    }
    Ok(SegmentsRead {
        entries,
        opened,
        usable,
        needed,
        unheld,
    })
}

/// The index of the newest segment `find` locates a key in.
fn newest_holder<T>(
    segments: &[Option<T>],
    find: impl Fn(&T) -> Result<Option<u32>, aft_store::segment::SegmentError>,
) -> Result<Option<usize>, DataError> {
    for (index, segment) in segments.iter().enumerate().rev() {
        let Some(segment) = segment else {
            continue;
        };
        #[cfg(test)]
        publication_tests::note_holder_probe();
        if find(segment).map_err(DataError::store)?.is_some() {
            return Ok(Some(index));
        }
    }
    Ok(None)
}
