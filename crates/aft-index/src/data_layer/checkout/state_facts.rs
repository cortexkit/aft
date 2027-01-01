//! What is known about the published states of a family without reading them
//! again.
//!
//! A published state never changes, and neither does a segment. So a state
//! is read once to learn which units it names and where they are, and the
//! answer is kept for as long as the state is the checkout's current one.
//!
//! The answer is not "where the state's readers look now". A reader takes
//! each unit from the newest segment that holds it, and another checkout may
//! publish a newer copy at any time: a whole build, a fold, a call graph
//! restored after a branch switch, or another version of AFT. What is kept
//! is a set of segments that *together hold everything the state names*.
//! That stays true whatever is published later, by whatever version, until
//! one of those segments leaves the family. Nobody has to report a change:
//! whoever uses the answer checks that the segments are still there, and the
//! state is read again when one is not.
//!
//! The answers are kept in memory, for one process. Another process's new
//! state is unknown here until the storage upkeep reads it, and an unknown
//! state may read anything.

use super::family_units::{UnitBits, PLANES};
use super::*;
use aft_store::family::{Manifest, SegmentEntry, StateRef};
use std::hash::{DefaultHasher, Hash, Hasher};

/// The units a state reads from one segment. They are named by that
/// segment's own numbering, so they mean nothing for another one.
#[derive(Clone, Debug)]
pub(super) struct ReadFrom {
    segment: SegmentEntry,
    units: Arc<UnitBits>,
}

impl ReadFrom {
    pub(super) fn new(segment: SegmentEntry, units: UnitBits) -> Self {
        Self {
            segment,
            units: Arc::new(units),
        }
    }

    pub(super) fn segment(&self) -> SegmentId {
        self.segment.id
    }

    /// The units, for a caller that has shown by [`Self::units_in`] that it
    /// has the right segment open.
    pub(super) fn units(&self) -> &UnitBits {
        &self.units
    }

    /// The units, if `segment`, which holds `held` units of each kind, is the
    /// one they were numbered in. A family that was removed and started
    /// again gives out the same segment ids.
    pub(super) fn units_in(
        &self,
        segment: &SegmentEntry,
        held: [u32; PLANES],
    ) -> Option<&UnitBits> {
        (self.segment == *segment && self.units.held() == held).then_some(&*self.units)
    }

    /// Whether the generation still names the segment.
    fn is_named_by(&self, manifest: &Manifest) -> bool {
        manifest.segment(self.segment.id) == Some(&self.segment)
    }
}

/// Whose call graph a state names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Graph {
    /// None: only its text is published.
    None,
    Current,
    /// One made by another version, whose content records have names this
    /// build cannot work out.
    Other,
}

impl Graph {
    pub(super) fn of(state: &CheckoutState) -> Self {
        let mut dependencies = crate::data_layer::content::GraphDependencies::default();
        for record in state.paths() {
            dependencies.observe(record);
        }
        Self::with(dependencies, state)
    }

    fn with(
        dependencies: crate::data_layer::content::GraphDependencies,
        state: &CheckoutState,
    ) -> Self {
        if dependencies.validate(state).is_some() {
            Self::Current
        } else if state.has_fragments() {
            Self::Other
        } else {
            Self::None
        }
    }
}

/// How many missing units are kept by name. A state misses units only when
/// the store is damaged, and then it may miss nearly all of them; kept for
/// every checkout of a large repository, that list would take far more
/// memory than everything else here.
pub(super) const MOST_MISSING: usize = 4096;

/// What one published state reads (see the module's description).
#[derive(Clone, Debug)]
pub(super) struct StateFacts {
    /// The segments that together hold what the state names, by id.
    pub(super) reads: Vec<ReadFrom>,
    /// What the state needs and no segment up to `looked_through` holds.
    pub(super) missing: Vec<ReadUnit>,
    /// Too much is missing to name it, so a later segment may hold some.
    pub(super) many_missing: bool,
    /// The newest segment searched for the missing units.
    pub(super) looked_through: SegmentId,
    /// Something is missing that a segment this build cannot read may hold,
    /// so every such segment counts as read.
    pub(super) wants_unusable: bool,
    pub(super) root: Option<PathBuf>,
    pub(super) graph: Graph,
    pub(super) sketch: Sketch,
    /// `None` when nobody asked yet.
    pub(super) vectors: Option<VectorsRead>,
}

/// The vector segments a state reads from. Vectors are published after the
/// state that needs them, so this only answers for the segments looked at.
#[derive(Clone, Debug)]
pub(super) struct VectorsRead {
    pub(super) reads: Vec<SegmentEntry>,
    pub(super) looked_at: Arc<[SegmentId]>,
}

impl VectorsRead {
    /// Whether every segment the state reads is still there. Otherwise its
    /// vectors may have moved into any other segment.
    pub(super) fn stands(&self, manifest: &Manifest) -> bool {
        self.reads
            .iter()
            .all(|entry| manifest.segment(entry.id) == Some(entry))
    }
}

impl StateFacts {
    /// Whether the facts still answer for the state in `manifest`: what they
    /// name is there, and nothing was published since that may hold what the
    /// state misses.
    pub(super) fn stand(&self, manifest: &Manifest) -> bool {
        let newer = manifest
            .segments()
            .last()
            .is_some_and(|entry| entry.id > self.looked_through);
        self.reads.iter().all(|read| read.is_named_by(manifest))
            && !(newer && (self.many_missing || !self.missing.is_empty()))
    }

    #[cfg(test)]
    pub(super) fn heap_bytes(&self) -> usize {
        self.reads
            .iter()
            .map(|read| std::mem::size_of::<ReadFrom>() + read.units.heap_bytes())
            .sum::<usize>()
            + std::mem::size_of_val(&*self.missing)
            + std::mem::size_of_val(&*self.sketch.smallest)
    }
}

/// How many hashes a [`Sketch`] keeps.
const SKETCH: usize = 128;

/// A few hashes of a state's files: enough to tell which of many states is
/// close to another one, without reading any of them.
#[derive(Clone, Debug)]
pub(super) struct Sketch {
    files: usize,
    /// The smallest hashes over path and content, ascending.
    smallest: Box<[u64]>,
}

impl Sketch {
    pub(super) fn of(state: &CheckoutState) -> Self {
        let mut hashes = state
            .paths()
            .iter()
            .map(|record| {
                let mut hasher = DefaultHasher::new();
                record.path.as_slice().hash(&mut hasher);
                record.content.hash(&mut hasher);
                hasher.finish()
            })
            .collect::<Vec<_>>();
        if hashes.len() > SKETCH {
            hashes.select_nth_unstable(SKETCH);
            hashes.truncate(SKETCH);
        }
        hashes.sort_unstable();
        Self {
            files: state.paths().len(),
            smallest: hashes.into(),
        }
    }

    /// About how many files are in only one of the two states. A file with
    /// another content counts twice, once for each state. Exact when the two
    /// together have no more different files than a sketch keeps.
    pub(super) fn differing(&self, other: &Self) -> usize {
        let (mut mine, mut theirs) = (&*self.smallest, &*other.smallest);
        let (mut seen, mut both) = (0_usize, 0_usize);
        // The smallest hashes of the two sets together are a sample of all
        // files of both; how many of the sample are in both says how much
        // the sets overlap.
        while seen < SKETCH {
            match (mine.first(), theirs.first()) {
                (Some(a), Some(b)) if a == b => {
                    both += 1;
                    mine = &mine[1..];
                    theirs = &theirs[1..];
                }
                (Some(a), Some(b)) if a < b => mine = &mine[1..],
                (_, Some(_)) => theirs = &theirs[1..],
                (Some(_), None) => mine = &mine[1..],
                (None, None) => break,
            }
            seen += 1;
        }
        if seen == 0 {
            return 0;
        }
        // With a share `both / seen` of the union common, the two sets'
        // sizes add up to `union * (1 + both / seen)`.
        (self.files + other.files) * (seen - both) / (seen + both)
    }
}

/// What the process knows about one state.
#[derive(Clone, Debug)]
pub(super) enum Fact {
    Reads(Arc<StateFacts>),
    /// The state cannot be read by this build: another format version, or
    /// damaged. It could read anything, and reading it again won't tell.
    Unreadable,
}

/// What the process knows about the current states of each family, by the
/// family's folder.
#[derive(Debug, Default)]
pub(super) struct FactStore {
    families: Mutex<HashMap<PathBuf, FamilyFacts>>,
    /// How many states were read to learn something, since the start.
    states_read: std::sync::atomic::AtomicUsize,
}

type FamilyFacts = HashMap<CheckoutId, (StateRef, Fact)>;

impl FactStore {
    fn families(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, FamilyFacts>> {
        self.families
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn get(&self, family: &Path, state: &StateRef) -> Option<Fact> {
        let families = self.families();
        let (known, fact) = families.get(family)?.get(&state.checkout)?;
        (known == state).then(|| fact.clone())
    }

    /// Keeps `fact` for `state`. Worktrees read mostly the same units of the
    /// same segments, and equal answers are stored once.
    pub(super) fn put(&self, family: &Path, state: StateRef, fact: Fact) {
        let mut families = self.families();
        let known = families.entry(family.to_path_buf()).or_default();
        let fact = match fact {
            Fact::Reads(mut facts) => {
                let same = |read: &ReadFrom| {
                    known.values().find_map(|(_, fact)| match fact {
                        Fact::Reads(facts) => facts
                            .reads
                            .iter()
                            .find(|other| {
                                other.segment == read.segment
                                    && !Arc::ptr_eq(&other.units, &read.units)
                                    && other.units == read.units
                            })
                            .map(|other| Arc::clone(&other.units)),
                        Fact::Unreadable => None,
                    })
                };
                let shared = facts.reads.iter().map(same).collect::<Vec<_>>();
                if shared.iter().any(Option::is_some) {
                    let facts = Arc::make_mut(&mut facts);
                    for (read, units) in facts.reads.iter_mut().zip(shared) {
                        if let Some(units) = units {
                            read.units = units;
                        }
                    }
                }
                Fact::Reads(facts)
            }
            Fact::Unreadable => Fact::Unreadable,
        };
        known.insert(state.checkout, (state, fact));
    }

    /// Forgets the checkouts that `manifest` no longer names.
    pub(super) fn keep_named(&self, family: &Path, manifest: &Manifest) {
        let mut families = self.families();
        if let Some(known) = families.get_mut(family) {
            known.retain(|checkout, _| manifest.checkout(*checkout).is_some());
            if known.is_empty() {
                families.remove(family);
            }
        }
    }

    /// Forgets the families in the folder `data` whose own folder is none of
    /// `names`, in order.
    pub(super) fn keep_families(&self, data: &Path, names: &[&str]) {
        self.families().retain(|family, _| {
            let name = family.file_name().and_then(|name| name.to_str());
            family.parent() != Some(data)
                || name.is_some_and(|name| names.binary_search(&name).is_ok())
        });
    }

    /// What the family's facts take in memory, each shared part once.
    #[cfg(test)]
    pub(super) fn bytes(&self, family: &Path) -> usize {
        let families = self.families();
        let mut seen = HashSet::new();
        families.get(family).map_or(0, |known| {
            known
                .values()
                .map(|(_, fact)| match fact {
                    Fact::Reads(facts) => {
                        let again = facts
                            .reads
                            .iter()
                            .filter(|read| !seen.insert(Arc::as_ptr(&read.units)))
                            .map(|read| read.units.heap_bytes())
                            .sum::<usize>();
                        std::mem::size_of::<StateFacts>() + facts.heap_bytes() - again
                    }
                    Fact::Unreadable => 0,
                })
                .sum()
        })
    }

    pub(super) fn forget(&self, family: &Path) {
        self.families().remove(family);
    }

    pub(super) fn states_read(&self) -> usize {
        self.states_read.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Reads and decodes the state `state` of `snapshot`. `None` when this build
    /// cannot use it. A state a newer build wrote is an error: nothing may be
    /// decided without it.
    pub(super) fn read_state(
        &self,
        snapshot: &Snapshot,
        state: &StateRef,
    ) -> Result<Option<(CheckoutState, Graph)>, DataError> {
        self.states_read
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        #[cfg(test)]
        publication_tests::note_state_decode();
        let mut dependencies = crate::data_layer::content::GraphDependencies::default();
        match snapshot.checkout_state_with_paths(state.checkout, |path| dependencies.observe(path))
        {
            Ok(Some(state)) => {
                let graph = Graph::with(dependencies, &state);
                Ok(Some((state, graph)))
            }
            Ok(None) => Err(DataError::Store(
                "a named checkout state is missing".to_string(),
            )),
            Err(error) if error.is_unusable_file() => Ok(None),
            Err(error) => Err(DataError::store(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_store::checkout::StatEvidence;

    fn state(contents: impl IntoIterator<Item = (usize, usize)>) -> CheckoutState {
        let paths = contents
            .into_iter()
            .map(|(path, content)| PathRecord {
                path: format!("{path:06}.txt").as_bytes().into(),
                kind: PathKind::Text,
                content: ContentKey::of(&content.to_le_bytes()),
                mode: 0,
                link: Default::default(),
                stat: StatEvidence::default().into(),
                language: Default::default(),
            })
            .collect();
        CheckoutState::new(Vec::new(), Digest128::of(b""), paths).unwrap()
    }

    /// A tree of `files` files, `changed` of them with another content.
    fn tree(files: usize, changed: usize) -> Sketch {
        Sketch::of(&state((0..files).map(|path| {
            (path, if path < changed { path + files } else { path })
        })))
    }

    #[test]
    fn a_sketch_of_few_files_counts_the_differing_ones_exactly() {
        let base = tree(SKETCH / 2, 0);
        for changed in [0, 1, 40, SKETCH / 2] {
            let other = tree(SKETCH / 2, changed);
            assert_eq!(base.differing(&other), 2 * changed);
            assert_eq!(other.differing(&base), 2 * changed);
        }
        let empty = tree(0, 0);
        assert_eq!(empty.differing(&empty), 0);
        assert_eq!(empty.differing(&base), SKETCH / 2);
    }

    #[test]
    fn a_sketch_of_many_files_orders_trees_by_how_far_they_are() {
        let base = tree(20_000, 0);
        let far =
            [200, 2_000, 10_000, 20_000].map(|changed| base.differing(&tree(20_000, changed)));
        assert!(far.is_sorted(), "{far:?}");
        assert!(far[0] < far[2] && far[1] < far[3], "{far:?}");
        assert_eq!(far[3], 40_000);
    }

    #[test]
    fn families_that_were_removed_are_forgotten() {
        let facts = FactStore::default();
        let state = StateRef {
            checkout: CheckoutId::from_digest(Digest128::of(b"one")),
            number: 1,
            len: 1,
            digest: Digest128::of(b"state"),
        };
        let families = ["storage/data/a", "storage/data/b", "elsewhere/c"].map(Path::new);
        for family in families {
            facts.put(family, state, Fact::Unreadable);
        }
        facts.keep_families(Path::new("storage/data"), &["b"]);
        assert_eq!(
            families.map(|family| facts.get(family, &state).is_some()),
            [false, true, true]
        );
    }

    #[test]
    fn units_are_only_given_out_for_the_segment_they_were_numbered_in() {
        let entry = |id, len| SegmentEntry {
            id: SegmentId::new(id),
            len,
        };
        let held = [2, 3, 4];
        let read = ReadFrom::new(entry(7, 100), UnitBits::none_of(held));
        assert!(read.units_in(&entry(7, 100), held).is_some());
        assert!(read.units_in(&entry(8, 100), held).is_none());
        assert!(read.units_in(&entry(7, 101), held).is_none());
        assert!(read.units_in(&entry(7, 100), [3, 2, 4]).is_none());
    }
}
