//! Adopting publications and applying a filesystem scan to the checkout it observed.

use super::other_version::Met;
use super::*;
use change_content::ScannedSources;

mod build_reports;
mod paths;
use crate::data_layer::content::language_for;
pub(super) use build_reports::BuildReports;
#[cfg(test)]
pub(super) use build_reports::BUILD_REPORT_LIMIT;

/// The language a changed file is parsed as: the one its path and bytes
/// choose, for a text file.
fn changed_language(record: &PathRecord, bytes: &[u8]) -> String {
    if !matches!(record.kind, PathKind::Text | PathKind::Large) {
        return String::new();
    }
    std::str::from_utf8(&record.path)
        .ok()
        .and_then(|path| language_for(path, bytes))
        .unwrap_or_default()
}

fn scan_bytes<'a>(
    read: Option<&'a (ContentKey, Vec<u8>)>,
    record: &PathRecord,
) -> Option<&'a [u8]> {
    let (key, bytes) = read?;
    (*key == record.content).then_some(bytes.as_slice())
}

/// `base` with every change's record in place of the base's.
pub(super) fn with_changes(
    base: &CheckoutState,
    changes: &BTreeMap<Vec<u8>, Change>,
) -> CheckoutState {
    let mut records = base
        .paths()
        .iter()
        .filter(|record| !changes.contains_key(record.path.as_slice()))
        .cloned()
        .collect::<Vec<_>>();
    records.extend(changes.values().filter_map(|change| change.record.clone()));
    CheckoutState::new(base.git.clone(), base.conversion, records)
        .expect("base paths without the changed ones, plus the changed ones")
        .with_root_of(base)
}

/// Paths whose member differs between two states of one checkout: added,
/// removed, or changed in content, kind, mode or link target.
pub(super) fn changed_members(before: &CheckoutState, after: &CheckoutState) -> Vec<Vec<u8>> {
    let same = same_member;
    let mut changed = BTreeSet::new();
    for record in before.paths() {
        match after.get(record.path.as_slice()) {
            Some(now) if same(record, now) => {}
            _ => {
                changed.insert(record.path.to_vec());
            }
        }
    }
    for record in after.paths() {
        if before.get(record.path.as_slice()).is_none() {
            changed.insert(record.path.to_vec());
        }
    }
    changed.into_iter().collect()
}

/// How many paths [`changed_members`] would list, counted no further than
/// `limit`.
pub(super) fn differing_members(a: &CheckoutState, b: &CheckoutState, limit: usize) -> usize {
    use std::cmp::Ordering;
    let (a, b) = (a.paths(), b.paths());
    let (mut i, mut j, mut differing) = (0, 0, 0);
    while differing < limit && (i < a.len() || j < b.len()) {
        let order = match (a.get(i), b.get(j)) {
            (Some(a), Some(b)) => a.path.cmp(&b.path),
            (Some(_), None) => Ordering::Less,
            _ => Ordering::Greater,
        };
        differing += usize::from(order != Ordering::Equal || !same_member(&a[i], &b[j]));
        i += usize::from(order != Ordering::Greater);
        j += usize::from(order != Ordering::Less);
    }
    differing
}

/// Whether two records of one path describe the same member: the same
/// content, kind, mode and link target, whatever their stat says.
pub(super) fn same_member(a: &PathRecord, b: &PathRecord) -> bool {
    a.kind == b.kind && a.content == b.content && a.mode == b.mode && a.link == b.link
}

impl Published {
    /// The generation that keeps this publication's segments on disk.
    pub(super) fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.lease.read().expect("no panics while holding it"))
    }

    /// Holds `next`, a later generation with the same state for this
    /// checkout, in place of the current lease, when every answer stays the
    /// same and no file read for one can be reclaimed. Gives `next` back
    /// when the publication has to be opened again instead.
    ///
    /// Segments never change and units are keyed by their content, so the
    /// same state read from the same segments gives the same answers. All of
    /// `segments` must still be named, not only those the state reads from:
    /// trigram frequencies count every text segment, and call-graph lookups
    /// probe every graph segment. A unit no segment held (`text` says whether
    /// texts count), or a failed read, may be found in the new generation, so
    /// neither is kept.
    fn move_lease(&self, next: Snapshot, text: bool) -> Option<Snapshot> {
        let named = self
            .segments
            .iter()
            .all(|segment| next.manifest().segment(segment.id()).is_some());
        if !named || (text && self.membership.missing() != 0) || !self.graph.failures().is_empty() {
            return Some(next);
        }
        // The new lease is on disk already, so the files stay protected while
        // the old one is released.
        let released = {
            let mut lease = self.lease.write().expect("no panics while holding it");
            if lease.generation() < next.generation() {
                std::mem::replace(&mut *lease, Arc::new(next))
            } else {
                Arc::new(next)
            }
        };
        drop(released);
        None
    }
}

/// A state reference pins the fragment keys. Each parsed path must also
/// still have its record, and neither graph may have a failed stored read.
fn equivalent_graph(before: &Published, after: &Published) -> bool {
    before.graph_built == after.graph_built
        && before.graph_version == after.graph_version
        && before.graph.failures().is_empty()
        && after.graph.failures().is_empty()
        && before.graph.parsed_files().eq(after.graph.parsed_files())
}

impl Checkout {
    /// An ignore file changes membership under its folder, not only its own
    /// contents. None means the root or Git's exclude file changed.
    pub(super) fn recording_scopes(&self, paths: &[Vec<u8>]) -> Option<Vec<Vec<u8>>> {
        let mut scopes = Vec::with_capacity(paths.len());
        for path in paths {
            match self.ignore_scope(path) {
                IgnoreScope::None => scopes.push(path.clone()),
                IgnoreScope::Folder(folder) => {
                    scopes.push(path.clone());
                    scopes.push(folder);
                }
                IgnoreScope::Whole => return None,
            }
        }
        Some(scopes)
    }

    pub(super) fn scan_recording(
        &self,
        base: &CheckoutState,
        scopes: Option<&[Vec<u8>]>,
        policy: &ScanPolicy,
    ) -> Result<RecordingScan, DataError> {
        let sink = ChangeSink::default();
        let scan_error = super::comparison::scan_error;
        let (state, changed, updated) = if let Some(scopes) = scopes {
            let scanned =
                scan_paths(&self.root, policy, base, scopes, &sink).map_err(scan_error)?;
            (scanned.state, scanned.changed, Some(scanned.updated))
        } else {
            let scanned = scan(&self.root, policy, Some(base), &sink).map_err(scan_error)?;
            let changed = changed_members(base, &scanned.state);
            (scanned.state, changed, None)
        };
        Ok((state, changed, updated, sink.finish()))
    }

    /// Gets the state served now. Before the first publication, the build's
    /// report set is the only recording needed.
    pub(super) fn recording_base(
        &self,
        reported: Option<&[Vec<u8>]>,
    ) -> Option<(Arc<CheckoutState>, u64)> {
        let read = || self.live.read().expect("no panics while holding it");
        let mut live = read();
        if let Some(paths) = reported.filter(|_| live.build_reports.is_some()) {
            drop(live);
            self.note_build_paths(paths);
            live = read();
        }
        live.state
            .clone()
            .or_else(|| live.current().cloned().map(Arc::new))
            .map(|base| (base, live.generation))
    }

    /// Serves the newest publication for this checkout, if any, and records
    /// files that differ from that publication.
    pub(super) fn adopt_newest(&self) -> Result<(), DataError> {
        self.adopt_publication(false).map(|_| ())
    }

    /// Opens a newer installed generation before another write. The result
    /// says whether the checkout's state changed, not whether the family
    /// generation changed: a sibling may publish without changing this checkout.
    pub(super) fn adopt_newer_publication(&self) -> Result<bool, DataError> {
        self.adopt_publication(true)
    }

    /// How many generations older than `newest` the one this checkout's
    /// publication keeps on disk is; 0 when it has none, or its live state
    /// is being changed.
    pub(crate) fn generations_behind(&self, newest: aft_store::ids::Generation) -> u64 {
        self.live
            .try_read()
            .ok()
            .and_then(|live| {
                live.published
                    .as_ref()
                    .map(|published| published.snapshot())
            })
            .map_or(0, |held| {
                newest.get().saturating_sub(held.generation().get())
            })
    }

    /// Advances the served snapshot when a sibling publishes a newer copy
    /// of the same checkout state, without scanning or changing readiness.
    /// When the new generation still names every segment the publication
    /// reads, only its lease moves: the publication, its identity, every
    /// cache keyed by it and the call-graph engine stay. Otherwise it is
    /// opened again from the new generation.
    pub(crate) fn advance_idle_publication(
        &self,
        generation: aft_store::ids::Generation,
    ) -> Result<(), DataError> {
        let current = {
            let Ok(live) = self.live.try_read() else {
                return Ok(());
            };
            let Some(current) = &live.published else {
                return Ok(());
            };
            if live.building || live.rescanning || current.snapshot().generation() >= generation {
                return Ok(());
            }
            Arc::clone(current)
        };
        let snapshot = self.family.snapshot().map_err(DataError::store)?;
        if !self.same_state_in(&current, &snapshot) {
            return Ok(());
        }
        let Some(snapshot) = current.move_lease(snapshot, self.planes.text) else {
            self.touch_memory();
            return Ok(());
        };
        let Some(next) = self.open_published(snapshot)? else {
            return Ok(());
        };
        if !equivalent_graph(&current, &next)
            || (self.planes.text && next.membership.missing() > current.membership.missing())
        {
            return Ok(());
        }

        let (Ok(_recording), Ok(mut slot)) = (self.recording.try_lock(), self.engine.try_lock())
        else {
            return Ok(());
        };
        let Ok(mut live) = self.live.try_write() else {
            return Ok(());
        };
        if live.building
            || live.rescanning
            || !live
                .published
                .as_ref()
                .is_some_and(|served| Arc::ptr_eq(served, &current))
        {
            return Ok(());
        }
        self.install_equivalent(&current, next, &mut live, &mut slot);
        Ok(())
    }

    fn install_equivalent(
        &self,
        current: &Arc<Published>,
        mut next: Published,
        live: &mut Live,
        slot: &mut Option<GraphEngine>,
    ) {
        next.dead_code = Arc::clone(&current.dead_code);
        let next = Arc::new(next);
        if let Some(graph) = &live.graph {
            live.graph = Some(Arc::new(
                graph.over_equivalent_base(Arc::clone(&next.graph)),
            ));
        }
        if let Some(engine) = slot
            .as_mut()
            .filter(|engine| Arc::ptr_eq(&engine.published, current))
        {
            engine.live.move_stored_base(&current.graph, &next.graph);
            engine.overlay = engine.overlay.over_equivalent_base(Arc::clone(&next.graph));
            engine.published = Arc::clone(&next);
        }
        live.published = Some(next);
        live.generation += 1;
        // The text cache stores segment ordinals. Recorded changes and
        // call-graph results are keyed by file and stay as they were.
        live.text_members = Arc::default();
        self.touch_memory();
    }

    fn same_state_in(&self, current: &Published, next: &Snapshot) -> bool {
        let before = current.snapshot();
        let before = before.manifest();
        before.generation() < next.generation()
            && before.checkout(self.checkout) == next.manifest().checkout(self.checkout)
    }

    fn adopt_publication(&self, only_newer: bool) -> Result<bool, DataError> {
        // A recording waits, so none lands between the scan and the swap.
        let recording = self.recording.lock().expect("no panics while holding it");
        if only_newer {
            let served = self
                .live
                .read()
                .expect("no panics while holding it")
                .published
                .as_ref()
                .map_or(aft_store::ids::Generation::EMPTY, |published| {
                    published.snapshot().generation()
                });
            if !self
                .family
                .has_manifest_above(served)
                .map_err(DataError::store)?
            {
                return Ok(false);
            }
        }
        let snapshot = self.family.snapshot().map_err(DataError::store)?;
        let same_state = {
            let live = self.live.read().expect("no panics while holding it");
            if only_newer && !self.needs_adoption(&live, &snapshot) {
                return Ok(false);
            }
            live.published
                .as_ref()
                .filter(|current| self.same_state_in(current, &snapshot))
                .cloned()
        };
        if let Some(current) = same_state {
            // The new segments do not publish any of our changes. Keep the
            // overlay, including forced rereads that a stat scan cannot find.
            let Some(snapshot) = current.move_lease(snapshot, self.planes.text) else {
                self.touch_memory();
                return Ok(false);
            };
            let next = self
                .open_published(snapshot)?
                .ok_or_else(|| DataError::Store("the published state is missing".to_string()))?;
            if equivalent_graph(&current, &next) {
                let mut slot = self.engine.lock().expect("no panics while holding it");
                let mut live = self.write_live();
                if live
                    .published
                    .as_ref()
                    .is_some_and(|served| Arc::ptr_eq(served, &current))
                {
                    self.install_equivalent(&current, next, &mut live, &mut slot);
                }
            } else {
                drop(recording);
                self.serve_reopened_fold(next, &current)?;
                self.notify_readiness_change();
            }
            return Ok(false);
        }
        match self.meet_publication(&snapshot)? {
            Met::Adopt => {}
            Met::Known => return Ok(false),
            Met::New => {
                // What it tells about the files is taken from the disk, as
                // when it is adopted.
                drop(recording);
                self.rescan()?;
                self.notify_readiness_change();
                return Ok(false);
            }
        }
        let Some(published) = self.open_published(snapshot)? else {
            return Ok(false);
        };
        let published = Arc::new(published);
        let sink = ChangeSink::default();
        let scanned = scan(
            &self.root,
            &self.layer.policy,
            Some(&published.state),
            &sink,
        )
        .map_err(|error| DataError::Scan(error.to_string()))?;
        let changed = changed_members(&published.state, &scanned.state);
        let keep = self.keeps_recorded_sources();
        let scan = PreparedScan::new(
            &published.state,
            scanned.state,
            &changed,
            None,
            sink.finish(),
            |_| keep,
        );
        let replaced_state = {
            let mut live = self.write_live();
            if only_newer && !self.needs_adoption(&live, &published.snapshot()) {
                // A concurrent publication may have finished during the scan.
                return Ok(false);
            }
            let replaced_state = live.published.as_ref().is_none_or(|current| {
                current.snapshot().manifest().checkout(self.checkout)
                    != published.snapshot().manifest().checkout(self.checkout)
            });
            // The scan finds filesystem edits again, but equal bytes do not
            // mean a pending parse was published. Keep that work if the new
            // state still has no recorded parse for those same bytes.
            live.changes.retain(|path, change| {
                self.planes.callgraph
                    && (!published.graph_built
                        || published.state.skipped_parses().contains_key(path))
                    && changed.binary_search(path).is_err()
                    && scan
                        .state
                        .get(path)
                        .zip(change.record.as_ref())
                        .is_some_and(|(current, pending)| same_member(current, pending))
            });
            let kept = live.changes.keys().cloned().collect::<BTreeSet<_>>();
            let mut unparsed = published.unparsed.clone();
            for (path, change) in &live.changes {
                if change.failed() {
                    unparsed.insert(path.clone());
                } else {
                    unparsed.remove(path);
                }
            }
            live.unparsed = Arc::new(unparsed);
            live.published = Some(published);
            if kept.is_empty() {
                live.text = Arc::default();
            } else {
                Arc::make_mut(&mut live.text).retain(|path| kept.contains(path));
            }
            live.text_members = Arc::default();
            live.callgraph_pending = Arc::new(kept);
            live.graph = None;
            live.refreshed = None;
            live.generation += 1;
            // Readers must see the new base and its scan-derived changes together.
            scan.install(&mut live);
            self.touch_memory();
            replaced_state
        };
        #[cfg(test)]
        publication_tests::observe_adoption_view(self);
        self.notify_readiness_change();
        Ok(replaced_state)
    }

    fn needs_adoption(&self, live: &Live, snapshot: &Snapshot) -> bool {
        live.published.as_ref().is_none_or(|current| {
            let before = current.snapshot();
            let before = before.manifest();
            let after = snapshot.manifest();
            // A publication for another checkout can leave this view's
            // state and segments unchanged. Keep pending resolutions then.
            before.generation() < after.generation()
                && (before.checkout(self.checkout) != after.checkout(self.checkout)
                    || before.segments() != after.segments())
        })
    }

    /// Makes the scan's state current, recording its changes and their content.
    /// Returns `false`, applying nothing, when a publication served since
    /// `generation` replaced the one `base` came from.
    pub(super) fn apply_scan(
        &self,
        base: &CheckoutState,
        generation: u64,
        (state, changed, updated, read): RecordingScan,
        policy: &ScanPolicy,
        keep: &[Vec<u8>],
    ) -> Result<bool, DataError> {
        let updated = updated.as_deref();
        if changed.is_empty()
            && updated.is_some_and(<[_]>::is_empty)
            && state.skipped_directories() == base.skipped_directories()
        {
            return Ok(self
                .live
                .read()
                .expect("no panics while holding it")
                .generation
                == generation);
        }
        let keep_all = self.keeps_recorded_sources();
        let scan = PreparedScan::new(base, state, &changed, updated, read, |path| {
            keep_all || keep.iter().any(|kept| kept.as_slice() == path)
        });
        let mut live = self.write_live();
        if policy.cancelled() {
            return Err(DataError::Cancelled);
        }
        if live.generation != generation {
            return Ok(false);
        }
        scan.install(&mut live);
        self.touch_memory();
        Ok(true)
    }

    fn keeps_recorded_sources(&self) -> bool {
        !self.only_workers.load(std::sync::atomic::Ordering::Acquire)
    }
}

pub(super) type RecordingScan = (
    CheckoutState,
    Vec<Vec<u8>>,
    Option<Vec<Vec<u8>>>,
    ScannedSources,
);

impl Live {
    pub(super) fn install_publication(&mut self, published: &Arc<Published>, covered: u64) {
        self.changes.retain(|_, change| change.sequence > covered);
        let kept = self.changes.keys().cloned().collect::<BTreeSet<_>>();
        self.state =
            (!kept.is_empty()).then(|| Arc::new(with_changes(&published.state, &self.changes)));
        let mut unparsed = published.unparsed.clone();
        for (path, change) in &self.changes {
            if change.failed() {
                unparsed.insert(path.clone());
            } else {
                unparsed.remove(path);
            }
        }
        self.unparsed = Arc::new(unparsed);
        self.published = Some(Arc::clone(published));
        self.generation += 1;
        // The new graph supersedes any refresh of the old one. The changes
        // kept over the new publication need to be resolved against it.
        self.graph = None;
        self.refreshed = None;
        Arc::make_mut(&mut self.text).retain(|path| kept.contains(path));
        self.text_members = Arc::default();
        self.callgraph_pending = Arc::new(kept);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data_layer::checkout::composed_checks::{candidates_for, family, write};

    #[test]
    fn observed_delete_is_not_lost_when_first_publication_takes_early_paths() {
        let root = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        write(
            root.path(),
            "deleted.ts",
            "export const deletionMarker = true;\n",
        );
        let layer = Arc::new(DataLayer::new(8 << 20, 2));
        let recording = Checkout::bind(layer.clone(), store.path(), family(), root.path()).unwrap();
        let publishing = Checkout::bind(layer, store.path(), family(), root.path()).unwrap();
        assert!(publishing.publish_text_first().unwrap());
        assert_eq!(
            candidates_for(&publishing.view().unwrap(), "deletionMarker"),
            ["deleted.ts"]
        );
        let scanned = publishing.family.snapshot().unwrap();
        std::fs::remove_file(root.path().join("deleted.ts")).unwrap();

        let (_reports, covered) = recording.track_build_reports();
        recording.record_paths(&[b"deleted.ts".to_vec()]).unwrap();
        assert!(recording.view().is_none());
        recording.serve_scanned(scanned, covered).unwrap();

        assert!(
            candidates_for(&recording.view().unwrap(), "deletionMarker").is_empty(),
            "the delete must be applied to the first served text view"
        );
    }
}

struct ScannedChange {
    path: Vec<u8>,
    text: OverlayEntry,
    record: Option<PathRecord>,
    content: Arc<ChangeContent>,
}

struct PreparedScan {
    state: CheckoutState,
    entries: Vec<ScannedChange>,
}

impl PreparedScan {
    fn new(
        base: &CheckoutState,
        mut state: CheckoutState,
        changed: &[Vec<u8>],
        updated: Option<&[Vec<u8>]>,
        mut read: ScannedSources,
        keep: impl Fn(&[u8]) -> bool,
    ) -> Self {
        // A record the scan read again keeps its language when its content
        // did not change; a changed text file gets the language its path and
        // bytes choose. Only changed paths get a language anew: a file read
        // again only because its stat moved (a touch, a copied checkout) has
        // the content it had.
        // C headers and ambiguous hardware description language (HDL) files may
        // need a parse to choose a language. The scan leaves HDL trees in
        // the bounded parser cache instead of keeping one per change.
        if let Some(updated) = updated {
            // A scoped scan already kept all untouched records. Restoring
            // languages by point lookup avoids flattening its path overlay.
            let reread = updated.iter().filter_map(|path| {
                let record = state.get(path)?;
                let language = if changed.binary_search(path).is_ok() {
                    scan_bytes(read.get(path), record).map(|bytes| changed_language(record, bytes))
                } else {
                    None
                };
                language
                    .or_else(|| {
                        let before = base.get(path)?;
                        (record.language.is_empty()
                            && before.content == record.content
                            && !before.language.is_empty())
                        .then(|| before.language.to_string())
                    })
                    .map(|language| (path.as_slice(), language))
            });
            let retry = changed
                .iter()
                .filter(|path| updated.binary_search(path).is_err())
                .filter_map(|path| {
                    let record = state.get(path)?;
                    let bytes = scan_bytes(read.get(path), record)?;
                    Some((path.as_slice(), changed_language(record, bytes)))
                });
            let languages = reread.chain(retry).collect::<Vec<_>>();
            state
                .set_languages_at(languages)
                .expect("a language a state stores");
        } else {
            let mut languages = Vec::new();
            for path in changed {
                if let Some(index) = state.position(path) {
                    let record = &state.paths()[index];
                    if let Some(bytes) = scan_bytes(read.get(path), record) {
                        languages.push((index, changed_language(record, bytes)));
                    }
                }
            }
            let mut extracted_at = languages
                .iter()
                .map(|(index, _)| *index)
                .collect::<Vec<_>>();
            extracted_at.sort_unstable();
            let mut before = base.paths().iter().peekable();
            for (index, record) in state.paths().iter().enumerate() {
                if !record.language.is_empty() || extracted_at.binary_search(&index).is_ok() {
                    continue;
                }
                while before.next_if(|before| before.path < record.path).is_some() {}
                if let Some(before) = before.peek().filter(|before| {
                    before.path == record.path
                        && before.content == record.content
                        && !before.language.is_empty()
                }) {
                    languages.push((index, before.language.to_string()));
                }
            }
            for (index, language) in languages {
                state
                    .set_language(index, language)
                    .expect("a language a state stores");
            }
        }
        let gaps = base
            .skipped_parses()
            .iter()
            .filter(|(path, _)| {
                changed.binary_search(path).is_err()
                    && state.get(path).is_some_and(|now| {
                        base.get(path).is_some_and(|before| {
                            same_member(before, now) && before.language == now.language
                        })
                    })
            })
            .map(|(path, reason)| (path.clone(), reason.clone()))
            .collect();
        state = state
            .with_skipped_parses(gaps)
            .expect("unchanged gap members");
        let mut entries = Vec::with_capacity(changed.len());
        for path in changed {
            let record = state.get(path).cloned();
            // Text queries read the new trigrams at once. The graph extracts
            // the source later, from retained bytes or a digest-checked read.
            let bytes = read.remove(path).and_then(|(key, bytes)| {
                record
                    .as_ref()
                    .is_some_and(|record| record.content == key)
                    .then_some(bytes)
            });
            let text = match (&record, &bytes) {
                (None, _) => OverlayEntry::Deleted,
                (Some(record), Some(bytes)) if record.kind == PathKind::Text => {
                    OverlayEntry::Content(overlay_contents::trigrams(record.content, bytes))
                }
                (Some(_), _) => OverlayEntry::Unindexed,
            };
            let content = match (&record, bytes) {
                (Some(record), Some(bytes)) => ChangeContent::recorded(record, bytes, keep(path)),
                _ => ChangeContent::nothing(),
            };
            entries.push(ScannedChange {
                path: path.clone(),
                text,
                record,
                content,
            });
        }
        Self { state, entries }
    }

    fn install(self, live: &mut Live) {
        live.state = Some(Arc::new(self.state));
        if self.entries.is_empty() {
            return;
        }
        live.sequence += 1;
        let sequence = live.sequence;
        // Each set is copied only when a view still holds it; otherwise the
        // changed paths are set in place.
        let text = Arc::make_mut(&mut live.text);
        let pending = Arc::make_mut(&mut live.callgraph_pending);
        let unparsed = Arc::make_mut(&mut live.unparsed);
        for ScannedChange {
            path,
            text: entry,
            record,
            content,
        } in self.entries
        {
            pending.insert(path.clone());
            let change = Change {
                sequence,
                record,
                content,
            };
            if change.failed() {
                unparsed.insert(path.clone());
            } else {
                unparsed.remove(&path);
            }
            text.set(path.clone(), entry);
            live.changes.insert(path, change);
        }
        live.text_members = Arc::default();
    }
}
