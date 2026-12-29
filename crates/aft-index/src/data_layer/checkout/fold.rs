//! Folding a checkout's segments into one, from what the store holds.
//!
//! Each publication of a checkout's changes adds a segment, so a checkout
//! that keeps editing comes to read its units from many of them. Past
//! [`super::COMPACT_AT`] of its own, or [`super::READ_AT`] in all (see
//! [`super::DeltaReport::wants_fold`]), its segments are folded: every
//! unit its published state reads (text units, content records and
//! call-graph fragments, with the terms each fragment is found by) is
//! copied from the newest segment holding it into one new segment, and
//! the generation that names it leaves out every segment no checkout reads
//! any more. Nothing is read from the checkout's files, parsed or resolved:
//! every unit is already stored. A whole build used to do this, reading and
//! parsing every file of the checkout again to write the same units.
//!
//! A fold keeps the units another checkout already reads where that one
//! reads them, chooses the segments it shares from as a build does
//! ([`Checkout::leave_out_shared`]), and retires what no checkout reads as a
//! build does ([`Checkout::unneeded`]), so afterwards the store holds what a
//! build would leave and the checkout answers as it did before.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use aft_store::cache::BlockCache;
use aft_store::checkout::CheckoutState;
use aft_store::content::{ContentSegment, RecordKey};
use aft_store::family::{Publication, Snapshot, WriteSession};
use aft_store::graph::{FragmentKey, GraphSegment};
use aft_store::ids::{CheckoutId, ContentKey, SegmentId};
use aft_store::segment::{Segment, SegmentError, SegmentWriter};
use aft_store::text::{Located, TextCopy, TextLocator, TextSegment};

use super::{
    checkpoint, elapsed_ms, known_sections, Checkout, DataError, DiskWrite, OtherStates, Planes,
    Published, ReadByOthers, ReadUnit, SharedUnits, WriteClass, COMPACT_AT, READ_AT,
};

/// What folding a checkout's segments did.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct FoldReport {
    /// Units the new segment holds.
    pub text_units: usize,
    pub records: usize,
    pub fragments: usize,
    /// What it left out because another checkout already reads it from a
    /// segment the fold shares, as a build leaves it out.
    pub shared: SharedUnits,
    /// Segments the checkout's text, content and call graph read from
    /// before the fold.
    pub read_before: usize,
    /// The new segment's length.
    pub segment_bytes: u64,
    /// Segments no checkout read any more, and other checkouts whose folder
    /// is gone, left out of the new generation as a build leaves them out.
    pub retired_segments: usize,
    pub retired_checkouts: usize,
    /// Files the reclamation after publishing removed, or why it could not
    /// run (the publication stands either way).
    pub reclaimed_files: usize,
    pub reclaim_error: Option<String>,
    pub ms: f64,
}

/// How a fold ended.
#[derive(Clone, Debug)]
pub enum Folded {
    Done(FoldReport),
    /// Another process published this checkout first. Nothing was written;
    /// the checkout serves that publication, as a build that stands down
    /// does.
    Superseded,
    /// The store cannot give what the fold needs: nothing is published, a
    /// segment cannot be read by this build, or a unit the publication
    /// names cannot be found or copied. Nothing was written; a whole build
    /// is needed, and this says why.
    NeedsBuild(String),
}

/// What [`Checkout::fold_other`] did: which other checkout of the family it
/// found due a fold, and the fold it ran on that checkout's behalf.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct OtherFoldReport {
    /// Other checkouts whose counts it examined: every checkout of the
    /// newest generation but this one and those whose folder is gone.
    pub examined: usize,
    /// The checkout it folded, by its root folder (`None` when none was
    /// due, or its root was not recorded).
    pub root: Option<PathBuf>,
    /// That checkout's counts before the fold, as a publication of its
    /// changes reports them: segments its text, content and call graph
    /// read that no other checkout reads, and all it reads.
    pub own_segments: usize,
    pub read_segments: usize,
    /// The fold, when one ran.
    pub fold: Option<FoldReport>,
    /// Why the due checkout could not be folded from what the store holds;
    /// nothing was written. Its next build or publication writes it again.
    pub skipped: Option<String>,
    /// Milliseconds spent finding the checkout, and in all.
    pub examine_ms: f64,
    pub ms: f64,
}

/// The block cache a fold copies through (see [`Checkout::fold`]). Each
/// segment is read in key order, a few blocks at a time per section, so a
/// few hundred blocks are as fast as a large cache: folding a 7,000-file
/// checkout's 21 segments took the same time with 16 MiB as with 256 MiB.
const COPY_CACHE: usize = 16 << 20;

/// Where a unit the fold copies is read from: the place in the manifest of
/// the segment holding it, and its ordinal there.
type Holder = (usize, u32);

/// Writes selected units from their original ordinals, including the status
/// of text stored without postings.
pub(super) fn write_units(
    writer: &mut SegmentWriter,
    segments: &[Arc<Segment>],
    units: impl IntoIterator<Item = (ReadUnit, Holder)>,
) -> Result<(), SegmentError> {
    let mut plan = Plan::default();
    for (unit, from) in units {
        match unit {
            ReadUnit::Text(key) => {
                plan.text.insert(key, TextFrom::Stored(from));
            }
            ReadUnit::Record(key) => {
                plan.records.insert(key, from);
            }
            ReadUnit::Fragment(key) => {
                plan.fragments.insert(key, from);
            }
        }
    }
    write(writer, segments, &plan)
}

/// Every unit a published state reads, each from the newest segment that
/// holds it, as readers take it.
#[derive(Default)]
struct Plan {
    text: BTreeMap<ContentKey, TextFrom>,
    records: BTreeMap<RecordKey, Holder>,
    fragments: BTreeMap<FragmentKey, Holder>,
}

/// A kept graph's content and fragment units, pinned by the publication
/// while the caller writes the projection or links its existing segment.
pub(super) struct GraphProjection {
    segments: Vec<Arc<Segment>>,
    plan: Plan,
    /// Keeps the segments on disk: the publication's own lease may move to
    /// a generation that no longer names one it does not read itself.
    _snapshot: Arc<Snapshot>,
}

impl GraphProjection {
    pub(super) fn load(published: &Published) -> Result<Self, DataError> {
        Self::load_planes(
            published,
            Planes {
                text: false,
                callgraph: true,
            },
        )
    }

    fn load_planes(published: &Published, planes: Planes) -> Result<Self, DataError> {
        let known = known_sections();
        let cache = Arc::new(BlockCache::new(COPY_CACHE));
        let snapshot = published.snapshot();
        let segments = snapshot
            .manifest()
            .segments()
            .iter()
            .map(|entry| {
                snapshot
                    .open_segment(entry.id, &known, Arc::clone(&cache))
                    .map(Arc::new)
                    .map_err(DataError::store)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let plan =
            Checkout::plan(&published.state, planes, &segments)?.map_err(DataError::Damaged)?;
        Ok(Self {
            segments,
            plan,
            _snapshot: snapshot,
        })
    }

    /// The plan has already looked up each required key. Matching its
    /// counts against the source tables proves that the segment has neither
    /// missing nor unneeded units; a mixed segment would also keep text or
    /// other planes alive after the publication no longer needs them.
    pub(super) fn exact_source(&self) -> Option<&Segment> {
        let place = self.plan.fragments.values().next()?.0;
        let segment = self.segments[place].as_ref();
        let allowed = aft_store::content::KNOWN
            .into_iter()
            .chain(aft_store::graph::KNOWN)
            .chain(aft_store::graph::KNOWN_OPTIONAL)
            .chain(aft_store::text::KNOWN);
        if !segment.has_only_sections(allowed)
            || self
                .plan
                .fragments
                .values()
                .chain(self.plan.records.values())
                .any(|&(source, _)| source != place)
        {
            return None;
        }
        // A kept projection made by the fold writer contains empty text
        // sections. It must not keep any real text units alive.
        if TextSegment::open(segment)
            .ok()?
            .is_some_and(|text| !text.is_empty())
        {
            return None;
        }
        let graph = GraphSegment::open(segment).ok()??;
        let records = ContentSegment::open(segment)
            .ok()?
            .map_or(0, |content| content.len());
        (graph.len() as usize == self.plan.fragments.len()
            && records as usize == self.plan.records.len())
        .then_some(segment)
    }

    pub(super) fn write(self, writer: &mut SegmentWriter) -> Result<(), SegmentError> {
        write(writer, &self.segments, &self.plan)
    }
}

/// Where a text unit comes from.
#[derive(Clone, Copy)]
enum TextFrom {
    /// An indexed unit, copied with its postings.
    Stored(Holder),
    /// A content whose trigrams are not indexed: its unit alone.
    Unindexed(TextCopy),
}

impl Plan {
    /// The places in the manifest of the segments the plan reads from.
    fn holders(&self) -> BTreeSet<usize> {
        let text = self.text.values().filter_map(|copy| match copy {
            TextFrom::Stored((place, _)) => Some(*place),
            TextFrom::Unindexed(_) => None,
        });
        text.chain(self.records.values().map(|(place, _)| *place))
            .chain(self.fragments.values().map(|(place, _)| *place))
            .collect()
    }

    fn units(&self) -> impl Iterator<Item = ReadUnit> + '_ {
        self.text
            .keys()
            .map(|key| ReadUnit::Text(*key))
            .chain(self.records.keys().map(|key| ReadUnit::Record(*key)))
            .chain(self.fragments.keys().map(|key| ReadUnit::Fragment(*key)))
    }

    /// Leaves out the units `shared` accepts, counting them.
    fn leave_out(&mut self, shared: impl Fn(ReadUnit) -> bool) -> SharedUnits {
        let before = (self.text.len(), self.records.len(), self.fragments.len());
        self.text.retain(|key, _| !shared(ReadUnit::Text(*key)));
        self.records
            .retain(|key, _| !shared(ReadUnit::Record(*key)));
        self.fragments
            .retain(|key, _| !shared(ReadUnit::Fragment(*key)));
        SharedUnits {
            text_units: before.0 - self.text.len(),
            records: before.1 - self.records.len(),
            fragments: before.2 - self.fragments.len(),
        }
    }
}

impl Checkout {
    /// Folds the segments the checkout's publication reads into one new
    /// segment, copying the stored units (see the module documentation).
    /// Changes recorded since the publication are left as they are: the
    /// new generation publishes the same state, and the changes stay laid
    /// over it. The call graph resolves them again from the new
    /// publication on its next refresh, since what it resolved was laid
    /// over the old one.
    ///
    /// # Errors
    ///
    /// When the store cannot be written, or a newer build wrote a file it
    /// names. If only the final directory sync runs out of space, the new
    /// generation still serves.
    pub fn fold(&self) -> Result<Folded, DataError> {
        let result = self.disk_write_attempt(WriteClass::Large, |attempt| self.fold_inner(attempt));
        self.note_write_pause("fold", &result);
        result
    }

    fn fold_inner(&self, attempt: &mut DiskWrite<'_>) -> Result<Folded, DataError> {
        let _alloc_label =
            crate::alloc_trace::scope(crate::alloc_trace::Label::SEGMENT_FOLD, Some(self.root()));
        let started = Instant::now();
        self.family.check_formats().map_err(DataError::store)?;
        checkpoint()?;
        let Some(published) = self
            .live
            .read()
            .expect("no panics while holding it")
            .published
            .clone()
        else {
            return Ok(Folded::NeedsBuild("nothing is published".to_string()));
        };
        if self.planes.callgraph && !published.graph_built {
            return Ok(Folded::NeedsBuild(
                "the publication has no call graph".to_string(),
            ));
        }
        let bound = self.bound_states();
        let mut session = self.writer()?;
        // With the writer held, no process publishes until this one does,
        // so this is the generation the fold changes.
        let snapshot = self.family.snapshot().map_err(DataError::store)?;
        if snapshot.manifest().checkout(self.checkout)
            != published.snapshot().manifest().checkout(self.checkout)
        {
            drop(session);
            self.adopt_newest()?;
            return Ok(Folded::Superseded);
        }
        let (_, mut report) = match self.fold_state(
            attempt,
            &mut session,
            &snapshot,
            self.checkout,
            &published.state,
            self.planes,
            &bound,
        )? {
            Ok(done) => done,
            Err(why) => return Ok(Folded::NeedsBuild(why)),
        };
        drop(session);
        drop(snapshot);
        let snapshot = self.family.snapshot().map_err(DataError::store)?;
        self.serve_folded(snapshot, &published)?;
        report.ms = elapsed_ms(started);
        Ok(Folded::Done(report))
    }

    /// Folds the segments `state`, the published state of `checkout` in
    /// `snapshot`, reads into one new segment, and publishes it with what
    /// no checkout reads any more left out, under `session`, which the
    /// caller holds over `snapshot`. `checkout` may be this checkout or
    /// another one of the family ([`Self::fold_other`]); the state stays
    /// the one published either way. Vector segments the states of `bound`
    /// read stay too (see [`Self::unneeded_besides`]). `Err` says why the
    /// store cannot give what the fold needs; nothing is published then.
    fn fold_state(
        &self,
        attempt: &mut DiskWrite<'_>,
        session: &mut WriteSession<'_>,
        snapshot: &Snapshot,
        checkout: CheckoutId,
        state: &CheckoutState,
        planes: Planes,
        bound: &[CheckoutState],
    ) -> Result<Result<(SegmentId, FoldReport), String>, DataError> {
        let known = known_sections();
        // What the fold reads it reads once, in order, so it reads through a
        // small cache of its own: through the block cache every checkout
        // shares, copying a large checkout's units evicted the blocks other
        // checkouts' queries keep reading. The fold opens each segment again
        // for this, apart from the shared copy, and closes it when it ends.
        let copying = Arc::new(BlockCache::new(COPY_CACHE));
        let mut segments = Vec::with_capacity(snapshot.manifest().segments().len());
        for entry in snapshot.manifest().segments() {
            match snapshot.open_segment(entry.id, &known, Arc::clone(&copying)) {
                Ok(segment) => segments.push(Arc::new(segment)),
                Err(error) if error.is_unusable_file() => {
                    return Ok(Err(format!("a segment this build cannot read: {error}")));
                }
                Err(error) => return Err(DataError::store(error)),
            }
        }
        let mut plan = match Self::plan(state, planes, &segments)? {
            Ok(plan) => plan,
            Err(why) => return Ok(Err(why)),
        };
        let read_before = plan.holders().len();
        let shared = self.share_from(snapshot, checkout, &mut plan)?;
        checkpoint()?;

        let mut pending = session.create_segment().map_err(DataError::store)?;
        #[cfg(any(test, feature = "test-support"))]
        crate::disk_full::inject_for_test(self.family.dir(), "fold").map_err(DataError::store)?;
        if let Err(error) = write(pending.writer(), &segments, &plan) {
            return match DataError::store(error) {
                refused @ (DataError::NewerFormat(_) | DataError::DiskFull) => Err(refused),
                error => Ok(Err(format!("a stored unit could not be copied: {error}"))),
            };
        }
        let segment = session.finish_segment(pending).map_err(DataError::store)?;
        // The new segment holds everything the state reads that other
        // checkouts do not read from where it shares, as a build's does.
        let unneeded = self.unneeded_besides(checkout, state, false, bound)?;
        let mut report = FoldReport {
            text_units: plan.text.len(),
            records: plan.records.len(),
            fragments: plan.fragments.len(),
            shared,
            read_before,
            retired_segments: unneeded.segments.len(),
            retired_checkouts: unneeded.checkouts.len(),
            ..FoldReport::default()
        };
        // The state stays the one published: it names its units by key,
        // and the new segment holds them under the same keys.
        attempt.publish(
            session,
            &Publication {
                add_segments: vec![segment],
                remove_segments: unneeded.segments,
                states: Vec::new(),
                retire_checkouts: unneeded.checkouts,
            },
        )?;
        report.segment_bytes = session.base().segment(segment).map_or(0, |entry| entry.len);
        // As after a build: a view still reading the older generation holds
        // a lease on it, so its files stay until the view drops.
        match session.reclaim() {
            Ok(reclaimed) => {
                report.reclaimed_files = reclaimed.removed_segments
                    + reclaimed.removed_states
                    + reclaimed.removed_manifests;
            }
            Err(error) => report.reclaim_error = Some(error.to_string()),
        }
        Ok(Ok((segment, report)))
    }

    /// Folds, on its behalf, the one other checkout of the family that
    /// reads from the most segments no other checkout reads, when its
    /// counts call for a fold by the rule its own publications follow
    /// ([`super::DeltaReport::wants_fold`]). A checkout folds itself only
    /// after publishing its changes, so one that stopped publishing (a
    /// worktree left idle with its folder still there) never did, and kept
    /// every segment it reads, many written by other checkouts that have
    /// since moved on, for the few units it still reads from each.
    ///
    /// The fold runs as [`Self::fold`] does, under the same writer, over
    /// that checkout's published state, and publishes no state: the other
    /// checkout keeps its state and reads its units from the new segment,
    /// the newest that holds them. One bound in a process (this one or
    /// another) keeps serving the generation it holds, whose files its
    /// lease keeps on disk, until it next publishes. At most one checkout is
    /// folded per call.
    ///
    /// # Errors
    ///
    /// When the store cannot be read or written, or a newer build wrote a
    /// file it names. If only the final directory sync runs out of space,
    /// the new generation remains published.
    pub fn fold_other(&self) -> Result<OtherFoldReport, DataError> {
        let result =
            self.disk_write_attempt(WriteClass::Large, |attempt| self.fold_other_inner(attempt));
        self.note_write_pause("fold_other", &result);
        result
    }

    fn fold_other_inner(&self, attempt: &mut DiskWrite<'_>) -> Result<OtherFoldReport, DataError> {
        let _alloc_label =
            crate::alloc_trace::scope(crate::alloc_trace::Label::SEGMENT_FOLD, Some(self.root()));
        let started = Instant::now();
        let mut report = OtherFoldReport::default();
        self.family.check_formats().map_err(DataError::store)?;
        checkpoint()?;
        // What checkouts bound here read now, published or not, read
        // before the writer is held.
        let bound = self.bound_states();
        let mut session = self.writer()?;
        let snapshot = self.family.snapshot().map_err(DataError::store)?;
        // A state this build cannot read could read any segment: nothing
        // can be counted then.
        let OtherStates::Read {
            mut states,
            mut ids,
            ..
        } = self.other_states(&snapshot)?
        else {
            return Ok(report);
        };
        let candidates = states.len();
        report.examined = candidates;
        // This checkout reads too, from its published state.
        match snapshot.checkout_state(self.checkout) {
            Ok(Some(own)) => {
                states.push(own);
                ids.push(self.checkout);
            }
            Ok(None) => {}
            Err(error) if error.is_unusable_file() => return Ok(report),
            Err(error) => return Err(DataError::store(error)),
        }
        let members = states.iter().collect::<Vec<_>>();
        let mut reads = vec![BTreeSet::new(); members.len()];
        self.segments_read_noting(&snapshot, &members, |member, _, holder| {
            reads[member].insert(holder);
        })?;
        // Each candidate's counts as its own publication reports them, and
        // of those due a fold, the one with the most segments only it reads.
        let due = (0..candidates)
            .map(|member| {
                let others = reads
                    .iter()
                    .enumerate()
                    .filter(|(other, _)| *other != member)
                    .flat_map(|(_, read)| read.iter().copied())
                    .collect::<HashSet<_>>();
                let own = reads[member]
                    .iter()
                    .filter(|place| !others.contains(place))
                    .count();
                (member, own, reads[member].len())
            })
            .filter(|(_, own, read)| *own > COMPACT_AT || *read > READ_AT)
            .max_by_key(|(member, own, read)| (*own, *read, std::cmp::Reverse(*member)));
        report.examine_ms = elapsed_ms(started);
        let Some((member, own, read)) = due else {
            report.ms = report.examine_ms;
            return Ok(report);
        };
        report.root = states[member].root().map(std::path::Path::to_path_buf);
        report.own_segments = own;
        report.read_segments = read;
        checkpoint()?;
        match self.fold_state(
            attempt,
            &mut session,
            &snapshot,
            ids[member],
            &states[member],
            Planes::ALL,
            &bound,
        )? {
            Ok((_, fold)) => report.fold = Some(fold),
            Err(why) => report.skipped = Some(why),
        }
        report.ms = elapsed_ms(started);
        Ok(report)
    }

    /// Copies into a new segment what `published` reads and `snapshot`, the
    /// generation that `session` changes, no longer names. The lease of
    /// `published` still keeps it on disk.
    pub(super) fn store_missing(
        &self,
        session: &mut WriteSession<'_>,
        snapshot: &Snapshot,
        published: &Published,
    ) -> Result<Vec<SegmentId>, DataError> {
        let mut held = GraphProjection::load_planes(published, self.planes)?;
        let read = self.segments_read_by(snapshot, &[&published.state])?;
        held.plan.leave_out(|unit| !read.unheld.contains(&unit));
        if held.plan.units().next().is_none() {
            return Ok(Vec::new());
        }
        let mut pending = session.create_segment().map_err(DataError::store)?;
        held.write(pending.writer()).map_err(DataError::store)?;
        let segment = session.finish_segment(pending).map_err(DataError::store)?;
        Ok(vec![segment])
    }

    /// Every unit `state` reads in the planes `planes` serves, from the
    /// newest of `segments` (the generation's, in manifest order) that holds
    /// it. `Err` names a fragment the state names that no segment holds:
    /// only a build can write it again. A text unit or content record no
    /// segment holds is one the publication serves without, and so does the
    /// fold.
    fn plan(
        state: &CheckoutState,
        planes: Planes,
        segments: &[Arc<Segment>],
    ) -> Result<Result<Plan, String>, DataError> {
        let mut plan = Plan::default();
        if planes.text {
            // TextLocator numbers only the segments with a text section.
            let mut places = Vec::new();
            let mut texts = Vec::new();
            for (place, segment) in segments.iter().enumerate() {
                if let Some(text) = TextSegment::open(segment).map_err(DataError::store)? {
                    places.push(place);
                    texts.push(text);
                }
            }
            let locator = TextLocator::build(&texts).map_err(DataError::store)?;
            for record in state.paths() {
                let copy = match locator.get(record.content) {
                    Some(Located::Indexed { segment, ordinal }) => {
                        TextFrom::Stored((places[segment as usize], ordinal))
                    }
                    Some(Located::Unindexed { status, len }) => {
                        TextFrom::Unindexed(TextCopy::Unindexed { len, status })
                    }
                    None => continue,
                };
                plan.text.insert(record.content, copy);
            }
        }
        if !planes.callgraph {
            return Ok(Ok(plan));
        }
        let contents = segments
            .iter()
            .map(|segment| ContentSegment::open(segment).map_err(DataError::store))
            .collect::<Result<Vec<_>, _>>()?;
        let graphs = segments
            .iter()
            .map(|segment| GraphSegment::open(segment).map_err(DataError::store))
            .collect::<Result<Vec<_>, _>>()?;
        for (position, record) in state.paths().iter().enumerate() {
            if !record.language.is_empty() {
                let key = crate::data_layer::content::record_key(record.content, &record.language);
                if let Some(holder) = newest(&contents, |content| content.find(key))? {
                    plan.records.insert(key, holder);
                }
            }
            if let Some(fragment) = state.fragment(position) {
                let key = FragmentKey::from_digest(fragment);
                match newest(&graphs, |graph| graph.find(key))? {
                    Some(holder) => {
                        plan.fragments.insert(key, holder);
                    }
                    None => {
                        return Ok(Err(format!(
                            "no segment holds the call graph of {}",
                            String::from_utf8_lossy(&record.path)
                        )));
                    }
                }
            }
        }
        Ok(Ok(plan))
    }

    /// Leaves out of `plan`, the units of checkout `checkout`, what the
    /// family's other checkouts read from the segments a build of it would
    /// share from (see [`Self::leave_out_shared`]).
    fn share_from(
        &self,
        snapshot: &Snapshot,
        checkout: CheckoutId,
        plan: &mut Plan,
    ) -> Result<SharedUnits, DataError> {
        let Some(read) = self.read_by_others_than(snapshot, checkout)? else {
            return Ok(SharedUnits::default());
        };
        let kept = shared_holders(&read, plan.units());
        Ok(plan.leave_out(|unit| {
            read.holder(unit)
                .is_some_and(|holder| kept.contains(&holder))
        }))
    }

    /// Serves the folded publication in `snapshot` in place of `started`,
    /// the one the fold began from, unless another publication has been
    /// served since (it was opened after the fold published, so it reads
    /// the new segment already). The changes recorded since stay laid over
    /// it; each is pending in the call graph again, since what the last
    /// refresh resolved was laid over the old publication's segments.
    pub(super) fn serve_folded(
        &self,
        snapshot: Snapshot,
        started: &Arc<Published>,
    ) -> Result<(), DataError> {
        let folded = self
            .open_published(snapshot)?
            .ok_or_else(|| DataError::Store("the published state is missing".to_string()))?;
        self.serve_reopened_fold(folded, started)
    }

    pub(super) fn serve_reopened_fold(
        &self,
        folded: Published,
        started: &Arc<Published>,
    ) -> Result<(), DataError> {
        self.touch_memory();
        let folded = Arc::new(folded);
        {
            let mut live = self.write_live();
            if !live
                .published
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, started))
            {
                return Ok(());
            }
            if self.planes.callgraph {
                live.callgraph_pending = Arc::new(live.changes.keys().cloned().collect());
            }
            live.published = Some(Arc::clone(&folded));
            live.generation += 1;
            live.graph = None;
            live.refreshed = None;
            live.text_members = Arc::default();
        }
        // The fold holds what the old publication held, so an engine that
        // has applied no change since it started from that one goes on from
        // the fold's; one that has is dropped, and the next refresh starts a
        // new one, as it resolved the changes over the old segments.
        self.carry_engine(started, &folded, &BTreeMap::new());
        Ok(())
    }
}

/// The segments a new segment shares units from, by place in the manifest:
/// of those the other checkouts read the given `units` from, the
/// [`super::SHARE_FROM`] that serve the most; between equals, the newer.
pub(super) fn shared_holders(
    read: &ReadByOthers,
    units: impl IntoIterator<Item = ReadUnit>,
) -> HashSet<usize> {
    let mut serves = HashMap::<usize, usize>::new();
    for unit in units {
        if let Some(holder) = read.holder(unit) {
            *serves.entry(holder).or_default() += 1;
        }
    }
    let mut ranked = serves.into_iter().collect::<Vec<_>>();
    ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(b.0.cmp(&a.0)));
    ranked
        .into_iter()
        .take(super::SHARE_FROM)
        .map(|(holder, _)| holder)
        .collect()
}

/// The place and ordinal of the unit `find` finds in the newest of
/// `segments` that holds it.
fn newest<T>(
    segments: &[Option<T>],
    find: impl Fn(&T) -> Result<Option<u32>, aft_store::segment::SegmentError>,
) -> Result<Option<Holder>, DataError> {
    for (place, segment) in segments.iter().enumerate().rev() {
        let Some(segment) = segment else {
            continue;
        };
        if let Some(ordinal) = find(segment).map_err(DataError::store)? {
            return Ok(Some((place, ordinal)));
        }
    }
    Ok(None)
}

/// Writes the plan's units into `writer`, each plane's sections copied from
/// the segments that hold its units.
fn write(
    writer: &mut aft_store::segment::SegmentWriter,
    segments: &[Arc<Segment>],
    plan: &Plan,
) -> Result<(), aft_store::segment::SegmentError> {
    // Each plane's writer takes the sources it copies from as a list; this
    // maps a segment's place in the manifest to its place in that list.
    fn sources<'s, T>(
        segments: &'s [Arc<Segment>],
        places: &BTreeSet<usize>,
        open: impl Fn(&'s Segment) -> Result<Option<T>, aft_store::segment::SegmentError>,
    ) -> Result<(Vec<T>, HashMap<usize, usize>), aft_store::segment::SegmentError> {
        let mut opened = Vec::new();
        let mut at = HashMap::new();
        for &place in places {
            if let Some(sections) = open(segments[place].as_ref())? {
                at.insert(place, opened.len());
                opened.push(sections);
            }
        }
        Ok((opened, at))
    }

    let places = plan
        .text
        .values()
        .filter_map(|copy| match copy {
            TextFrom::Stored((place, _)) => Some(*place),
            TextFrom::Unindexed(_) => None,
        })
        .collect();
    let (texts, at) = sources(segments, &places, TextSegment::open)?;
    let units = plan
        .text
        .iter()
        .map(|(key, copy)| {
            let copy = match *copy {
                TextFrom::Stored((place, ordinal)) => TextCopy::Stored {
                    source: at[&place],
                    ordinal,
                },
                TextFrom::Unindexed(copy) => copy,
            };
            (*key, copy)
        })
        .collect::<Vec<_>>();
    aft_store::text::write_folded(writer, &texts, &units)?;
    drop((texts, units));

    let places = plan.records.values().map(|(place, _)| *place).collect();
    let (contents, at) = sources(segments, &places, ContentSegment::open)?;
    let units = plan
        .records
        .iter()
        .map(|(key, (place, ordinal))| (*key, at[place], *ordinal))
        .collect::<Vec<_>>();
    aft_store::content::write_folded(writer, &contents, &units)?;
    drop((contents, units));

    let places = plan.fragments.values().map(|(place, _)| *place).collect();
    let (graphs, at) = sources(segments, &places, GraphSegment::open)?;
    let units = plan
        .fragments
        .iter()
        .map(|(key, (place, ordinal))| (*key, at[place], *ordinal))
        .collect::<Vec<_>>();
    aft_store::graph::write_folded(writer, &graphs, &units)
}
