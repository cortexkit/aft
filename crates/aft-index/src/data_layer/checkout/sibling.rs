//! Starting from the publication of another checkout of the repository.
//!
//! When another checkout has published the call graph of the same files, or
//! nearly, this one need not work it out again. It publishes that state as
//! its own, reads the files that differ, and resolves the call graph for
//! them and every file they reach, as an edit is processed. Two places do so:
//! a checkout with nothing published yet, for its first build, and one whose
//! refresh gave up, before it builds everything again.
//!
//! What makes a published state usable here: it names a call-graph fragment
//! for every parsed file, made by this version's extractor. A checkout whose
//! first build has published only its text names none. The files a state
//! records are always the ones its fragments were resolved from, also in a
//! folder whose changed files still wait to be resolved, as in a new worktree
//! that only workers use: its state is then a copy of the state it started
//! from, and the waiting files are in no publication. So comparing the
//! recorded files tells how far the graph itself is from this checkout's
//! files, whatever that folder holds on disk now.
//!
//! The state's segments need no lease between the comparison and the
//! publication. They stay in the store while the state that names them is
//! current, and the store's writer checks that it still is before it lets
//! this checkout's state name them too.

use super::family_units::{OpenSegments, Units};
use super::state_facts::{Fact, Sketch, StateFacts};
use super::unread_graph::DifferingFiles;
use super::*;
use aft_store::family::StateRef;

#[cfg(test)]
pub(super) mod tests;

/// How often the closest state is looked for when the checkout that published
/// it publishes again, or is retired, before it can be taken over. Its new
/// state is usually as close, and the comparison takes far less time than the
/// scan before it, so one that is edited all the time is soon caught.
const TRIES: usize = 4;

/// Another checkout's published state, close to this one's files.
struct Sibling {
    published_as: StateRef,
    state: CheckoutState,
    graph_version: String,
    /// How many paths differ from it.
    differing: usize,
}

/// How starting from another checkout's publication ended.
pub(super) enum SiblingStart {
    /// None was close enough, or each one found was published again or
    /// retired before this checkout could take it over. Nothing changed.
    Nowhere,
    Done(Built),
    /// This checkout's publication is the other one's state now, but
    /// resolving what differs from it went over its limit or failed.
    GaveUp,
}

/// What a finished build or start did.
pub(super) struct Built {
    pub(super) report: BuildReport,
    /// The refresh that resolved what differed from another checkout's
    /// publication; `None` when the build resolved every file.
    pub(super) refreshed: Option<UpdateStats>,
}

impl From<BuildReport> for Built {
    fn from(report: BuildReport) -> Self {
        Self {
            report,
            refreshed: None,
        }
    }
}

/// What came of publishing another checkout's state for this one.
enum TakeOver {
    Serving,
    /// Another process published this checkout first.
    Superseded,
    /// The other checkout was published again or retired since its state was
    /// read, so the store may no longer hold what that state names.
    Gone,
    /// The store holds it for this checkout now but cannot open it.
    Unreadable,
}

/// How far a build has got with the ways around resolving every file.
pub(super) struct BuildCourse {
    /// A refresh gave up and asked for this build.
    pub(super) after_refresh: bool,
    /// How many paths the refresh that gave up had to resolve.
    pub(super) gave_up_at: usize,
    /// Cleared once a refresh from another checkout's publication has given
    /// up: then everything is built.
    pub(super) may_start_from_sibling: bool,
    /// What this checkout served before it took over a state whose refresh
    /// gave up, to keep a copy of its graph once the build has published.
    pub(super) previous: Option<Arc<Published>>,
    /// Segments found damaged in the closest checkout's state. The build
    /// writes what it needs from them again instead of sharing it.
    pub(super) damaged: HashSet<SegmentId>,
    /// What earlier steps of the build add to its report.
    pub(super) started_from_sibling: Option<usize>,
    pub(super) text_ready_ms: Option<f64>,
}

impl BuildCourse {
    /// The course of a build whose cause is not a refresh that gave up.
    pub(super) fn build() -> Self {
        Self {
            after_refresh: false,
            gave_up_at: usize::MAX,
            may_start_from_sibling: true,
            previous: None,
            damaged: HashSet::new(),
            started_from_sibling: None,
            text_ready_ms: None,
        }
    }

    /// The course of a build for a refresh that gave up on `paths` paths.
    pub(super) fn after_refresh(paths: usize) -> Self {
        Self {
            after_refresh: true,
            gave_up_at: paths,
            ..Self::build()
        }
    }
}

/// How many states one search reads at most. In a family of hundreds of
/// worktrees, reading all of them took longer than the build it was to save.
const LOOKS: usize = 8;

/// A state is close enough to end the search when it differs in at most this
/// many paths, or one in [`CLOSE_SHARE`] of them: a refresh from there takes
/// about as long as from the very closest one.
const CLOSE: usize = 64;
const CLOSE_SHARE: usize = 200;

/// Another checkout's state, read and found usable (see the module's
/// description).
struct Candidate {
    published_as: StateRef,
    state: CheckoutState,
    graph_version: String,
}

/// The search for the closest of a family's published states.
struct Search<'s> {
    snapshot: &'s Snapshot,
    /// States known to have a usable call graph, with a sketch of their
    /// files.
    known: Vec<(StateRef, Arc<StateFacts>)>,
    /// States nothing is known about, the one published last at the end.
    unknown: Vec<StateRef>,
    /// The first usable one of the unknown states, when one had to be read
    /// to learn that there is any.
    first: Option<Candidate>,
    looks: usize,
}

impl<'s> Search<'s> {
    fn new(checkout: &Checkout, snapshot: &'s Snapshot) -> Self {
        let mut known = Vec::new();
        let mut unknown = Vec::new();
        for state in snapshot.manifest().checkouts() {
            if state.checkout == checkout.checkout {
                continue;
            }
            match checkout.layer.facts.get(checkout.family.dir(), state) {
                Some(Fact::Reads(facts)) => {
                    if facts.graph == Graph::Current
                        && !facts.root.as_deref().is_some_and(folder_is_gone)
                    {
                        known.push((*state, facts));
                    }
                }
                Some(Fact::Unreadable) => {}
                None => unknown.push(*state),
            }
        }
        // A worktree is mostly made from one that was worked on lately.
        unknown.sort_by_cached_key(|state| checkout.family.published_at(state));
        Self {
            snapshot,
            known,
            unknown,
            first: None,
            looks: LOOKS,
        }
    }

    /// Whether there is any usable state, reading unknown ones until one is
    /// found: without one, the caller need not read its own files.
    fn finds_any(&mut self) -> Result<bool, DataError> {
        if self.known.is_empty() && self.first.is_none() {
            self.first = self.next_unknown()?;
        }
        Ok(!self.known.is_empty() || self.first.is_some())
    }

    fn next_unknown(&mut self) -> Result<Option<Candidate>, DataError> {
        while self.looks > 0 {
            let Some(state) = self.unknown.pop() else {
                break;
            };
            if let Some(candidate) = self.look_at(state)? {
                return Ok(Some(candidate));
            }
        }
        Ok(None)
    }

    fn look_at(&mut self, state_ref: StateRef) -> Result<Option<Candidate>, DataError> {
        self.looks -= 1;
        #[cfg(test)]
        publication_tests::note_state_decode();
        let mut dependencies = crate::data_layer::content::GraphDependencies::default();
        match self
            .snapshot
            .checkout_state_with_paths(state_ref.checkout, |path| dependencies.observe(path))
        {
            Ok(Some(state)) if !state.root().is_some_and(folder_is_gone) => Ok(dependencies
                .validate(&state)
                .map(|graph_version| Candidate {
                    published_as: state_ref,
                    state,
                    graph_version,
                })),
            Ok(_) => Ok(None),
            // One this build cannot read is no place to start from.
            Err(error) if error.is_unusable_file() => Ok(None),
            Err(error) => Err(DataError::store(error)),
        }
    }

    /// The state that differs least from `now`, of those looked at that
    /// differ in at most `most` paths. The states with a sketch come first,
    /// by how much they seem to differ, then the others, newest first. The
    /// first one that is close enough ends the search.
    fn closest(mut self, now: &CheckoutState, most: usize) -> Result<Option<Sibling>, DataError> {
        let close = CLOSE.max(now.paths().len() / CLOSE_SHARE);
        let sketch = Sketch::of(now);
        // The best one last, to take from the end.
        let mut known = std::mem::take(&mut self.known);
        known.sort_by_cached_key(|(_, facts)| std::cmp::Reverse(facts.sketch.differing(&sketch)));
        let mut found: Option<Sibling> = None;
        loop {
            let candidate = match known.pop().filter(|_| self.looks > 0) {
                Some((state, _)) => match self.look_at(state)? {
                    Some(candidate) => candidate,
                    None => continue,
                },
                None => match self.first.take() {
                    Some(first) => first,
                    None => match self.next_unknown()? {
                        Some(candidate) => candidate,
                        None => break,
                    },
                },
            };
            let limit = found
                .as_ref()
                .map_or(most.saturating_add(1), |found| found.differing);
            let differing = differing_members(&candidate.state, now, limit);
            if differing < limit {
                found = Some(Sibling {
                    published_as: candidate.published_as,
                    state: candidate.state,
                    graph_version: candidate.graph_version,
                    differing,
                });
                if differing <= close {
                    break;
                }
            }
        }
        Ok(found)
    }
}

impl Checkout {
    /// Builds a checkout with nothing published from the publication of the
    /// checkout whose files differ least from this one's, among those the
    /// search looks at ([`Search::closest`]). When only workers
    /// use this checkout, what differs waits for the first reader of its call
    /// graph (see [`unread_graph`]). A worktree made from another checkout
    /// differs from it in a handful of files, and every new one used to read
    /// and parse every file and resolve the whole call graph again (15 to
    /// 60 s on 6 to 8 cores for a large repository), only for its build to
    /// find nearly every unit already stored.
    ///
    /// Every input the call graph records is keyed by a path inside the
    /// checkout: a symlink is recorded by its target's bytes, which differ
    /// when a link leaves the checkout for another folder, and resolution
    /// never follows a link out of the checkout. So two checkouts whose
    /// files are the same resolve the same wherever their folders are, and
    /// the paths that differ are all the changes there are.
    ///
    /// Every file is read once to learn its content, and none is parsed.
    /// Finds nowhere to start when no other checkout has a call graph
    /// published, or when more than a quarter of the paths differ from the
    /// closest one (a cold build then costs about as much).
    pub(super) fn start_from_sibling(
        &self,
        build_started: Instant,
        course: &mut BuildCourse,
        attempt: &mut DiskWrite<'_>,
    ) -> Result<SiblingStart, DataError> {
        let snapshot = self.family.snapshot().map_err(DataError::store)?;
        if snapshot.manifest().checkout(self.checkout).is_some() {
            return Ok(SiblingStart::Nowhere);
        }
        let mut search = Search::new(self, &snapshot);
        if !search.finds_any()? {
            return Ok(SiblingStart::Nowhere);
        }
        checkpoint()?;
        let started = Instant::now();
        let scanned = scan(&self.root, &self.layer.policy, None, &ContentOnly)
            .map_err(|error| DataError::Scan(error.to_string()))?;
        let scan_ms = elapsed_ms(started);
        let mut sibling = search.closest(&scanned.state, usize::MAX - 1)?;
        drop(snapshot);
        let mut tries = 1;
        let sibling = loop {
            let Some(close) = sibling.take().filter(|sibling| {
                let paths = scanned.state.paths().len();
                sibling.differing * 4 <= paths.max(sibling.state.paths().len())
            }) else {
                return Ok(SiblingStart::Nowhere);
            };
            checkpoint()?;
            match self.take_over(&close, &scanned.state, None, attempt)? {
                TakeOver::Serving => break close,
                TakeOver::Superseded => {
                    self.adopt_newest()?;
                    return Ok(SiblingStart::Done(
                        BuildReport {
                            superseded: true,
                            ..BuildReport::default()
                        }
                        .into(),
                    ));
                }
                TakeOver::Gone if tries < TRIES => {
                    tries += 1;
                    let snapshot = self.family.snapshot().map_err(DataError::store)?;
                    sibling =
                        Search::new(self, &snapshot).closest(&scanned.state, usize::MAX - 1)?;
                }
                TakeOver::Gone => return Ok(SiblingStart::Nowhere),
                TakeOver::Unreadable => return Ok(SiblingStart::GaveUp),
            }
        };
        course.gave_up_at = sibling.differing;
        course.started_from_sibling = Some(sibling.differing);
        course.text_ready_ms = Some(elapsed_ms(build_started));
        checkpoint()?;
        let Some(settled) = self.settle_differing(attempt)? else {
            return Ok(SiblingStart::GaveUp);
        };
        self.sibling_built(&sibling, scan_ms, course.text_ready_ms, settled)
            .map(SiblingStart::Done)
    }

    /// Starts from the publication of another checkout that is much closer to
    /// this one's files than what this checkout's last refresh gave up on.
    /// Both states are known, so the comparison reads no file. Whatever fails
    /// after this checkout's publication was replaced counts as giving up, so
    /// that a damaged state leads to a build instead of an error.
    pub(super) fn start_from_closer_sibling(
        &self,
        course: &mut BuildCourse,
    ) -> Result<Option<Built>, DataError> {
        if !course.may_start_from_sibling || !self.planes.text || !self.planes.callgraph {
            return Ok(None);
        }
        let started = self.disk_write_attempt(WriteClass::Large, |attempt| {
            for _ in 0..TRIES {
                if let Some(end) = self.take_closer_sibling(course, attempt)? {
                    return Ok(end);
                }
            }
            Ok(SiblingStart::Nowhere)
        });
        match started {
            Ok(SiblingStart::Nowhere) => Ok(None),
            Ok(SiblingStart::Done(built)) => {
                // No build is left to resume from what an earlier one kept.
                self.discard_build_workspace();
                Ok(Some(built))
            }
            Ok(SiblingStart::GaveUp) => {
                course.may_start_from_sibling = false;
                Ok(None)
            }
            Err(
                error @ (DataError::Cancelled
                | DataError::DiskFull
                | DataError::DiskFullWaiting
                | DataError::NewerFormat(_)),
            ) => Err(error),
            Err(error) => {
                crate::slog_warn!(
                    "data layer: {} could not start from another checkout's index, so it builds its own: {error}",
                    self.root.display()
                );
                course.may_start_from_sibling = false;
                self.clear_engine_for_build();
                Ok(None)
            }
        }
    }

    /// One try of [`Self::start_from_closer_sibling`]; `None` when the state
    /// it found was replaced before it could be taken over.
    fn take_closer_sibling(
        &self,
        course: &mut BuildCourse,
        attempt: &mut DiskWrite<'_>,
    ) -> Result<Option<SiblingStart>, DataError> {
        let started = Instant::now();
        let Some(now) = self.current_contents() else {
            return Ok(Some(SiblingStart::Nowhere));
        };
        let most = self.most_worth_taking_over(&now, course);
        let snapshot = self.family.snapshot().map_err(DataError::store)?;
        let before = snapshot.manifest().checkout(self.checkout).copied();
        let sibling = Search::new(self, &snapshot).closest(&now, most)?;
        let compare_ms = elapsed_ms(started);
        let Some(sibling) = sibling else {
            crate::slog_info!(
                "call-graph refresh gave up: root={} no other checkout differs in at most {most} files; compared in {compare_ms:.0} ms",
                self.root.display()
            );
            return Ok(Some(SiblingStart::Nowhere));
        };
        if let Some(damaged) = self.damage_in(&snapshot, &sibling.state)? {
            course.damaged = damaged;
            crate::slog_warn!(
                "data layer: {} does not start from another checkout's index, because part of it is damaged",
                self.root.display()
            );
            return Ok(Some(SiblingStart::Nowhere));
        }
        drop(snapshot);
        checkpoint()?;
        let previous = self.previous_for_keep(before.as_ref());
        self.clear_engine_for_build();
        match self.take_over(&sibling, &now, before.as_ref(), attempt)? {
            TakeOver::Serving => course.previous = previous,
            TakeOver::Gone => return Ok(None),
            // The build finds the other process's publication and serves it.
            TakeOver::Superseded => return Ok(Some(SiblingStart::Nowhere)),
            TakeOver::Unreadable => {
                course.previous = previous;
                return Ok(Some(SiblingStart::GaveUp));
            }
        }
        course.gave_up_at = sibling.differing;
        let text_ready_ms = course.text_ready_ms;
        checkpoint()?;
        let Some(settled) = self.resolve_differing(attempt)? else {
            return Ok(Some(SiblingStart::GaveUp));
        };
        if let Some(previous) = course.previous.take() {
            let snapshot = self.family.snapshot().map_err(DataError::store)?;
            if let Some(installed) = snapshot.manifest().checkout(self.checkout).copied() {
                drop(snapshot);
                self.keep_after_publication(previous, installed);
            }
        }
        crate::slog_info!(
            "call graph taken over from another checkout: root={} from={} differing={} compare_ms={compare_ms:.0} total_ms={:.0}",
            self.root.display(),
            sibling.state.root().unwrap_or(Path::new("")).display(),
            sibling.differing,
            elapsed_ms(started)
        );
        self.sibling_built(&sibling, 0.0, text_ready_ms, settled)
            .map(|built| Some(SiblingStart::Done(built)))
    }

    /// The files this checkout holds now, as far as its recorded changes say.
    pub(super) fn current_contents(&self) -> Option<Arc<CheckoutState>> {
        let live = self.live.read().expect("no panics while holding it");
        live.state.clone().or_else(|| {
            live.published
                .as_ref()
                .map(|published| Arc::new(published.state.clone()))
        })
    }

    /// The most paths another state of the repository may differ in from
    /// `now` to be worth starting from. A refresh from there has to be likely
    /// to stay within its limit, and it has to start much closer than the
    /// refresh that gave up: how far a change reaches varies too much for a
    /// slightly smaller one to promise a better end.
    pub(super) fn most_worth_taking_over(
        &self,
        now: &CheckoutState,
        course: &BuildCourse,
    ) -> usize {
        let own = {
            let live = self.live.read().expect("no panics while holding it");
            live.published
                .clone()
                .filter(|published| published.graph_built)
        }
        .map_or(course.gave_up_at, |published| {
            differing_members(&published.state, now, course.gave_up_at)
        });
        let parsed = now
            .paths()
            .iter()
            .filter(|record| !record.language.is_empty())
            .count();
        RefreshBudget::likely_changes(parsed).min(own / 2)
    }

    /// `None` when everything `state` names in `snapshot` is there and
    /// undamaged, and otherwise the damaged segments it reads from, none when
    /// something is only missing. Reading the segments whole takes well under
    /// a second; a refresh or a reader that finds the damage later has done
    /// its work for nothing.
    fn damage_in(
        &self,
        snapshot: &Snapshot,
        state: &CheckoutState,
    ) -> Result<Option<HashSet<SegmentId>>, DataError> {
        let segments = OpenSegments::of(snapshot, &self.layer.cache);
        let read = segments.and_then(|segments| {
            let facts = Units::open(&segments)?.facts_of(
                state,
                Graph::Current,
                self.layer.policy.max_indexed_len,
            )?;
            Ok((segments, facts))
        });
        let (segments, facts) = match read {
            Ok(read) => read,
            Err(DataError::Store(_)) => return Ok(Some(HashSet::new())),
            Err(error) => return Err(error),
        };
        let mut damaged = HashSet::new();
        for (entry, segment) in segments.entries.iter().zip(&segments.opened) {
            checkpoint()?;
            let whole = match segment {
                Some(segment) => {
                    !facts.reads.iter().any(|read| read.segment() == entry.id)
                        || segment.verify().is_ok()
                }
                None => !facts.wants_unusable,
            };
            if !whole {
                damaged.insert(entry.id);
            }
        }
        let missing = facts.many_missing
            || facts
                .missing
                .iter()
                .any(|unit| matches!(unit, ReadUnit::Fragment(_)));
        Ok((missing || !damaged.is_empty()).then_some(damaged))
    }

    /// Publishes `sibling`'s state as this checkout's and serves it as a bind
    /// serves a publication: what differs from it on disk is recorded as
    /// changes, those made meanwhile included, and text queries read them at
    /// once. `now` is what this checkout holds, and `before` its publication
    /// in the store when that was read.
    fn take_over(
        &self,
        sibling: &Sibling,
        now: &CheckoutState,
        before: Option<&StateRef>,
        attempt: &mut DiskWrite<'_>,
    ) -> Result<TakeOver, DataError> {
        let state = &sibling.state;
        // The sibling's records, with this checkout's stat for each path
        // whose member is the same, so serving the state reads only the
        // files that differ. Another file's stat never proves a file
        // unchanged: it names another file id.
        let records = state
            .paths()
            .iter()
            .map(|record| match now.get(record.path.as_slice()) {
                Some(own) if same_member(record, own) => PathRecord {
                    stat: own.stat,
                    ..record.clone()
                },
                _ => record.clone(),
            })
            .collect::<Vec<_>>();
        let fragments = (0..records.len())
            .map(|index| state.fragment(index))
            .collect();
        let gaps = state
            .skipped_parses()
            .iter()
            .filter(|(path, _)| {
                now.get(path)
                    .zip(state.get(path))
                    .is_some_and(|(own, record)| same_member(record, own))
            })
            .map(|(path, reason)| (path.clone(), reason.clone()))
            .collect();
        let start = CheckoutState::new(now.git.clone(), now.conversion, records)
            .map_err(DataError::store)?
            .with_root_of(now)
            .with_skipped_parses(gaps)
            .map_err(DataError::store)?
            .with_fragments_for(fragments, &sibling.graph_version)
            .map_err(DataError::store)?;

        #[cfg(test)]
        tests::before_take_over(self);
        let mut session = self.writer()?;
        if session.base().checkout(self.checkout) != before {
            return Ok(TakeOver::Superseded);
        }
        if session.base().checkout(sibling.published_as.checkout) != Some(&sibling.published_as) {
            return Ok(TakeOver::Gone);
        }
        let written = session
            .write_checkout_state(self.checkout, &start)
            .map_err(DataError::store)?;
        // The new state names what the other one names.
        let facts = match self
            .layer
            .facts
            .get(self.family.dir(), &sibling.published_as)
        {
            Some(Fact::Reads(theirs)) => Arc::new(StateFacts {
                root: start.root().map(Path::to_path_buf),
                ..(*theirs).clone()
            }),
            _ => {
                let snapshot = self.family.snapshot().map_err(DataError::store)?;
                self.reading_after(
                    &session,
                    &snapshot,
                    &[],
                    self.checkout,
                    &start,
                    Graph::Current,
                )?
                .facts
            }
        };
        attempt.publish(
            &mut session,
            &Publication {
                states: vec![written],
                ..Publication::default()
            },
        )?;
        self.note_facts(written, facts);
        drop(session);
        self.adopt_newest()?;
        attempt.next_phase()?;
        let live = self.live.read().expect("no panics while holding it");
        let serving = live.published.as_ref().is_some_and(|published| {
            published.graph_built
                && published.snapshot().manifest().checkout(self.checkout) == Some(&written)
        });
        Ok(if serving {
            TakeOver::Serving
        } else {
            TakeOver::Unreadable
        })
    }

    fn sibling_built(
        &self,
        sibling: &Sibling,
        scan_ms: f64,
        text_ready_ms: Option<f64>,
        settled: DifferingFiles,
    ) -> Result<Built, DataError> {
        let segment_bytes = self
            .family
            .snapshot()
            .map_err(DataError::store)?
            .manifest()
            .segments()
            .iter()
            .map(|entry| entry.len)
            .sum();
        let delta = settled.delta.as_ref();
        Ok(Built {
            report: BuildReport {
                files: sibling.state.paths().len(),
                started_from_sibling: Some(sibling.differing),
                shared: delta.map(|delta| delta.shared).unwrap_or_default(),
                text_units: delta.map_or(0, |delta| delta.text_units),
                scan_ms,
                resolve_ms: settled.resolve_ms,
                publish_ms: settled.publish_ms,
                text_ready_ms,
                segment_bytes,
                retired_segments: delta.map_or(0, |delta| delta.retired_segments),
                retired_checkouts: delta.map_or(0, |delta| delta.retired_checkouts),
                ..BuildReport::default()
            },
            refreshed: Some(settled.refreshed.unwrap_or_default()),
        })
    }
}
