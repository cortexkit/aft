use super::conversion::ChangeInput;
use super::*;
use crate::data_layer::callgraph::resolver_pool;
use crate::data_layer::graph_store::RefreshedFragment;
#[cfg(feature = "test-hooks")]
use crate::data_layer::refresh_probe;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[cfg(all(test, target_os = "linux"))]
mod pending_measure;
#[cfg(all(test, target_os = "linux"))]
mod reuse_measure;
#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct RefreshCounters {
    refreshes: AtomicU64,
    guard_fallbacks: AtomicU64,
    precheck_fallbacks: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[doc(hidden)]
pub struct RefreshCounts {
    pub(crate) refreshes: u64,
    pub(crate) guard_fallbacks: u64,
    pub(crate) precheck_fallbacks: u64,
}

#[derive(Default)]
pub(super) struct RefreshWork<'a> {
    pub(super) guard: Option<&'a RefreshMemory>,
    pub(super) stats: UpdateStats,
    pub(super) stored: StoredRecords,
}

impl fmt::Display for RefreshWork<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stats = &self.stats;
        write!(
            formatter,
            "changed={} rebound={} replayed={} resolved={} dispatch_replayed={} dispatch_recomputed={} site_files={} touched={} peak_growth_bytes=",
            stats.changed_paths, stats.rebound, stats.replayed, stats.resolved,
            stats.dispatch_replayed, stats.dispatch_recomputed, stats.sites_resolved, stats.touched.len()
        )?;
        match self.guard.and_then(RefreshMemory::peak_growth) {
            Some(bytes) => write!(formatter, "{bytes}"),
            None => formatter.write_str("unknown"),
        }
    }
}

/// How a refresh ended.
pub(super) enum RefreshEnd {
    /// Nothing waits to be resolved, or a running build resolves what does.
    Nothing,
    Applied(UpdateStats),
    Rerecord(Vec<Vec<u8>>),
    /// It went over its limit on `paths` paths and changed nothing. The
    /// reservation keeps other builds and refreshes away until the
    /// publication is replaced; a refresh inside a build has none, since
    /// that build does it.
    GaveUp {
        paths: usize,
        reservation: Option<BuildReservation>,
    },
}

fn superseded(live: &Live) -> bool {
    !live.building && live.refreshed.is_some() && !live.callgraph_pending.is_empty()
}

/// What [`Checkout::take_superseded_overlay`] took out of a checkout.
/// Dropping it frees many small allocations, so drop it outside any lock.
#[must_use]
pub struct SupersededOverlay {
    _graph: Option<Arc<OverlaySlices<Arc<StoredSlices>>>>,
    _refreshed: Option<Arc<Refreshed>>,
    _pending: Arc<BTreeSet<Vec<u8>>>,
}

impl GraphEngine {
    /// The fragment of every file this engine resolved or filed again since
    /// its publication, by path. What a refresh encoded is shared, not copied.
    pub(super) fn refreshed_fragments(&self) -> BTreeMap<String, RefreshedFragment> {
        let mut files = self.live.refiled();
        files.extend(self.refreshed.replaced.keys().cloned());
        files
            .into_iter()
            .filter_map(|file| {
                let key = self.live.inputs.parses.key(&file)?;
                let resolution = self.live.resolved.encoded(&file, &key)?;
                let filed = self
                    .refreshed
                    .replaced
                    .get(&file)
                    // Made from exactly this encoding.
                    .filter(|refreshed| Arc::ptr_eq(&refreshed.resolution, &resolution))
                    .and_then(|refreshed| refreshed.filed.clone())
                    .zip(self.overlay.encoded(&file));
                Some((file, RefreshedFragment { resolution, filed }))
            })
            .collect()
    }
}

impl Checkout {
    #[doc(hidden)]
    pub fn refresh_counts(&self) -> RefreshCounts {
        RefreshCounts {
            refreshes: self.refresh_counts.refreshes.load(Relaxed),
            guard_fallbacks: self.refresh_counts.guard_fallbacks.load(Relaxed),
            precheck_fallbacks: self.refresh_counts.precheck_fallbacks.load(Relaxed),
        }
    }

    /// Whether the files resolved since the publication save the next refresh
    /// nothing: an edit still waits to be resolved, so nothing can publish
    /// them, and the engine that resolved them is gone, so the refresh that
    /// resolves the edit starts from the publication and resolves every
    /// change again. Waits for no lock; a held one answers `false`.
    #[must_use]
    pub fn overlay_superseded(&self) -> bool {
        self.engine.try_lock().is_ok_and(|engine| engine.is_none())
            && self.live.try_read().is_ok_and(|live| superseded(&live))
    }

    /// Takes those files out when [`Self::overlay_superseded`]; every change
    /// is then pending in the call graph again. Until the next refresh,
    /// readers that do not wait for one see the published graph for all of
    /// them. Waits for no lock and frees nothing: the caller drops the result.
    pub fn take_superseded_overlay(&self) -> Option<SupersededOverlay> {
        // Held throughout, so no refresh starts from what is taken here.
        let engine = self.engine.try_lock().ok()?;
        if engine.is_some() {
            return None;
        }
        let mut live = self.live.try_write().ok()?;
        if !superseded(&live) {
            return None;
        }
        let pending = Arc::new(live.changes.keys().cloned().collect());
        let taken = SupersededOverlay {
            _pending: std::mem::replace(&mut live.callgraph_pending, pending),
            _graph: live.graph.take(),
            _refreshed: live.refreshed.take(),
        };
        self.touch_memory();
        Some(taken)
    }

    /// Resolves the call graph again for the paths changed since the
    /// publication, and lays the files whose resolution changed over the
    /// published graph. Returns `None` when nothing needed it.
    ///
    /// # Errors
    ///
    /// When a stored record or fragment cannot be read, or resolution
    /// fails. The pending paths stay pending then.
    pub fn refresh_callgraph(&self) -> Result<Option<UpdateStats>, DataError> {
        self.refresh_callgraph_with(&self.refresh_memory())
    }

    fn refresh_memory(&self) -> RefreshMemory {
        #[cfg(test)]
        if super::cold_build_probe::force_fallback() {
            return RefreshMemory::simulated(1, |_, _| Some(2));
        }
        RefreshMemory::start(self.family.dir())
    }

    pub(super) fn refresh_callgraph_with(
        &self,
        guard: &RefreshMemory,
    ) -> Result<Option<UpdateStats>, DataError> {
        let _alloc_label = self.refresh_label();
        checkpoint()?;
        let result = self
            .refresh_with_recording(None, guard)
            .and_then(|end| self.finish_refresh(end));
        self.touch_memory();
        self.note_outcome("refresh", &result);
        result
    }

    fn refresh_label(&self) -> crate::alloc_trace::ScopeGuard {
        crate::alloc_trace::scope(
            crate::alloc_trace::Label::CALLGRAPH_REFRESH,
            Some(&self.root),
        )
    }

    /// Replaces the publication when the refresh gave up on it.
    fn finish_refresh(&self, end: RefreshEnd) -> Result<Option<UpdateStats>, DataError> {
        match end {
            RefreshEnd::Nothing => Ok(None),
            RefreshEnd::Applied(stats) => Ok(Some(stats)),
            RefreshEnd::Rerecord(_) => unreachable!("handled before finishing a refresh"),
            RefreshEnd::GaveUp { paths, reservation } => {
                let reservation = reservation.expect("no build runs around this refresh");
                self.build_after_refresh(reservation, paths).map(Some)
            }
        }
    }

    /// The refresh a build runs itself after it took over another checkout's
    /// publication. When it gives up, the build goes on with every file.
    pub(super) fn refresh_in_build(
        &self,
        attempt: &mut DiskWrite<'_>,
    ) -> Result<RefreshEnd, DataError> {
        let _alloc_label = self.refresh_label();
        checkpoint()?;
        let result = self.refresh_with_recording(Some(attempt), &self.refresh_memory());
        self.touch_memory();
        result
    }

    fn refresh_with_recording(
        &self,
        mut building: Option<&mut DiskWrite<'_>>,
        guard: &RefreshMemory,
    ) -> Result<RefreshEnd, DataError> {
        loop {
            checkpoint()?;
            match self.refresh_inner(building.as_deref_mut(), guard, || {
                self.family_records().unwrap_or_default()
            })? {
                RefreshEnd::Rerecord(paths) => self.rerecord_paths(&paths, true)?,
                end => return Ok(end),
            }
        }
    }

    fn refresh_inner(
        &self,
        mut building: Option<&mut DiskWrite<'_>>,
        guard: &RefreshMemory,
        open_records: impl FnOnce() -> StoredRecords,
    ) -> Result<RefreshEnd, DataError> {
        // Enter here so callers that supply their own record reader still
        // count the refresh's allocations against its ceiling.
        let _metered = guard.enter();
        let by_build = building.is_some();
        let (published, state, changes, covered, invalidated) = {
            let live = self.live.read().expect("no panics while holding it");
            if live.building && !by_build {
                return Ok(RefreshEnd::Nothing);
            }
            let Some(published) = live.published.clone() else {
                return Ok(RefreshEnd::Nothing);
            };
            let state = live
                .state
                .clone()
                .unwrap_or_else(|| Arc::new(published.state.clone()));
            // What earlier refreshes since the publication resolved again,
            // each file in the class its budget admitted it to.
            let invalidated = live
                .refreshed
                .as_ref()
                .map_or_else(Default::default, |refreshed| {
                    let full = refreshed
                        .replaced
                        .keys()
                        .filter(|file| !refreshed.sites_only.contains(*file))
                        .chain(&refreshed.removed)
                        .cloned()
                        .collect::<BTreeSet<_>>();
                    let sites = refreshed
                        .sites_only
                        .iter()
                        .filter(|file| refreshed.replaced.contains_key(*file))
                        .cloned()
                        .collect::<BTreeSet<_>>();
                    (full, sites)
                });
            (
                published,
                state,
                live.changes.clone(),
                live.sequence,
                invalidated,
            )
        };
        // Without a call graph there is nothing to update; the build that
        // makes one covers every change recorded before its scan.
        if changes.is_empty() || !published.graph_built || !self.planes.callgraph {
            return Ok(RefreshEnd::Nothing);
        }
        match self.try_kept_graph(&published, guard, building.as_deref_mut())? {
            kept_graph::Restore::Skipped => {}
            kept_graph::Restore::Applied(stats) => {
                self.refresh_counts.refreshes.fetch_add(1, Relaxed);
                return Ok(RefreshEnd::Applied(stats));
            }
            kept_graph::Restore::Fallback(fallback, work, reservation) => {
                return Ok(self.gave_up(fallback, work, reservation));
            }
        }
        // Opening the family's reader needs I/O. Do it before locking the
        // engine; if the store cannot be opened, the source bytes still work.
        let stored = if changes
            .values()
            .any(|change| change.content.peek().is_none())
        {
            open_records()
        } else {
            StoredRecords::default()
        };
        // An update that stopped part way through dropped its engine before
        // anything else could read the mutex, so a poisoned lock only means
        // the engine must start again.
        let mut slot = self.engine.lock().unwrap_or_else(|poisoned| {
            self.engine.clear_poison();
            let mut slot = poisoned.into_inner();
            self.clear_engine_slot(&mut slot);
            slot
        });
        if self.is_building() && !by_build {
            return Ok(RefreshEnd::Nothing);
        }
        if !self
            .live
            .read()
            .expect("no panics while holding it")
            .published
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &published))
        {
            return Ok(RefreshEnd::Nothing);
        }
        let parsed = slot.as_ref().map_or_else(
            || published.graph.parsed_files().count(),
            |engine| engine.live.inputs.parses.len(),
        );
        let mut budget = RefreshBudget::new(parsed, invalidated.0, invalidated.1);
        let mut work = RefreshWork {
            guard: Some(guard),
            stats: UpdateStats {
                changed_paths: changes.len(),
                ..UpdateStats::default()
            },
            stored,
        };
        // A damaged stored record or fragment can stop the update where it
        // expects one (every file the engine lists has a parse and a
        // resolution). Such a stop fails this refresh as damage, and the
        // engine, whose state it may have left half-updated, starts again.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.update_engine(
                &mut slot,
                &published,
                &state,
                &changes,
                &mut budget,
                &mut work,
            )
        }));
        drop(budget);
        let (stats, served) = match outcome {
            Ok(Ok(EngineUpdate::Applied(served))) => {
                if served.is_some() {
                    crate::slog_info!(
                        "call-graph refresh: root={} guard_fallback=false {work}",
                        self.root.display()
                    );
                }
                (served.is_some().then_some(work.stats), served)
            }
            Ok(Ok(EngineUpdate::Rerecord(paths))) => return Ok(RefreshEnd::Rerecord(paths)),
            Ok(Ok(fallback @ (EngineUpdate::Cold(_) | EngineUpdate::Memory(_)))) => {
                // No incremental engine or its decoded state overlaps the cold
                // builder. Watcher events keep recording over the publication.
                self.clear_engine_slot(&mut slot);
                let reservation = if by_build { None } else { self.reserve_build() };
                drop(slot);
                if !by_build && reservation.is_none() {
                    return Ok(RefreshEnd::Nothing);
                }
                return Ok(self.gave_up(fallback, work, reservation));
            }
            Ok(Err(error)) => {
                self.clear_engine_slot(&mut slot);
                crate::slog_info!(
                    "call-graph refresh stopped: root={} guard_fallback=false {work}",
                    self.root.display()
                );
                return Err(error);
            }
            Err(panic) => {
                self.clear_engine_slot(&mut slot);
                crate::slog_info!(
                    "call-graph refresh stopped: root={} guard_fallback=false {work}",
                    self.root.display()
                );
                let message = panic
                    .downcast_ref::<&str>()
                    .map(|message| (*message).to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "no message".to_string());
                let failures = published.graph.failures();
                return Err(DataError::Damaged(if failures.is_empty() {
                    format!("the call-graph update stopped: {message}")
                } else {
                    failures.join("; ")
                }));
            }
        };
        // An engine a refresh changed is kept for the next one, and counts
        // against the budget every checkout's engine shares.
        let kept = stats.is_some().then(|| {
            self.layer.engines.touch(&self.engine);
            slot.as_mut()
                .filter(|_| self.layer.engines.measure_due(&self.engine))
                .map(|engine| {
                    engine.measure_after_publication = true;
                    engine.census_bytes()
                })
        });
        let mut live = self.write_live();
        if live
            .published
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &published))
        {
            if let Some((overlay, refreshed)) = served {
                live.graph = Some(Arc::new(overlay));
                live.refreshed = Some(Arc::new(refreshed));
                self.refresh_counts.refreshes.fetch_add(1, Relaxed);
            }
            let resolved = live
                .changes
                .iter()
                .filter(|(_, change)| change.sequence <= covered)
                .map(|(path, _)| path.clone())
                .collect::<BTreeSet<_>>();
            if let Some(state) = &live.state {
                let mut gaps = state.skipped_parses().clone();
                for path in &resolved {
                    gaps.remove(path);
                    if let Extracted::GrammarGap(reason) = live.changes[path].content.get() {
                        gaps.insert(path.clone(), reason.clone());
                    }
                }
                live.state = Some(Arc::new(
                    state
                        .as_ref()
                        .clone()
                        .with_skipped_parses(gaps)
                        .expect("current change gaps"),
                ));
            }
            // The refresh extracted these changes, so each one whose
            // extraction failed now counts as unparsed. The set is copied
            // only when that changes it and a view still holds it.
            let live = &mut *live;
            for path in &resolved {
                let failed = live.changes.get(path).is_some_and(Change::failed);
                if failed != live.unparsed.contains(path) {
                    let unparsed = Arc::make_mut(&mut live.unparsed);
                    if failed {
                        unparsed.insert(path.clone());
                    } else {
                        unparsed.remove(path);
                    }
                }
            }
            live.callgraph_pending = Arc::new(
                live.callgraph_pending
                    .iter()
                    .filter(|path| !resolved.contains(*path))
                    .cloned()
                    .collect(),
            );
        }
        // An idle adoption must see the engine and its served overlay from
        // the same refresh. Release the engine only once both are installed.
        drop(live);
        drop(slot);
        if let Some(bytes) = kept {
            self.layer.engines.kept(&self.engine, bytes);
        }
        Ok(stats.map_or(RefreshEnd::Nothing, RefreshEnd::Applied))
    }

    /// Counts and logs a refresh that went over its limit.
    fn gave_up(
        &self,
        fallback: EngineUpdate,
        work: RefreshWork<'_>,
        reservation: Option<BuildReservation>,
    ) -> RefreshEnd {
        match fallback {
            EngineUpdate::Cold(limit) => {
                self.refresh_counts.precheck_fallbacks.fetch_add(1, Relaxed);
                crate::slog_info!(
                    "data layer cold refresh: root={} guard_fallback=false {work}; {limit}",
                    self.root.display()
                );
            }
            EngineUpdate::Memory(limit) => {
                self.refresh_counts.guard_fallbacks.fetch_add(1, Relaxed);
                crate::slog_info!(
                    "call-graph refresh exceeded its memory ceiling: growth={} ceiling={} sites={} files={}; root={} guard_fallback=true {work}",
                    limit.growth, limit.ceiling, limit.sites, limit.files, self.root.display()
                );
            }
            EngineUpdate::Applied(..) | EngineUpdate::Rerecord(_) => {
                unreachable!("only cold fallbacks reach this branch")
            }
        }
        RefreshEnd::GaveUp {
            paths: work.stats.changed_paths,
            reservation,
        }
    }

    /// Applies `changes` to the engine in `slot` (started from `published`
    /// when it is missing or was started from an older one), returning the
    /// update's statistics and, when it applied anything, the graph and
    /// resolutions to serve.
    pub(super) fn update_engine(
        &self,
        slot: &mut Option<GraphEngine>,
        published: &Arc<Published>,
        state: &Arc<CheckoutState>,
        changes: &BTreeMap<Vec<u8>, Change>,
        budget: &mut RefreshBudget,
        work: &mut RefreshWork<'_>,
    ) -> Result<EngineUpdate, DataError> {
        match self.update_engine_checked(slot, published, state, changes, budget, work) {
            Ok(update) => Ok(update),
            Err(UpdateError::Limit(limit)) => Ok(EngineUpdate::Cold(limit)),
            Err(UpdateError::Stop(RefreshStop::Memory(limit))) => Ok(EngineUpdate::Memory(limit)),
            Err(UpdateError::Stop(RefreshStop::Cancelled)) => Err(DataError::Cancelled),
            Err(UpdateError::Resolve(error)) => Err(DataError::resolve(error)),
            Err(UpdateError::Data(error)) => Err(error),
        }
    }

    fn update_engine_checked(
        &self,
        slot: &mut Option<GraphEngine>,
        published: &Arc<Published>,
        state: &Arc<CheckoutState>,
        changes: &BTreeMap<Vec<u8>, Change>,
        budget: &mut RefreshBudget,
        work: &mut RefreshWork<'_>,
    ) -> Result<EngineUpdate, UpdateError> {
        let guard = work.guard;
        let stored = std::mem::take(&mut work.stored);
        // This test needs neither extraction nor an engine start. A single
        // watcher batch can already be larger than incremental admission.
        budget
            .check_changed(changes.len())
            .map_err(UpdateError::Limit)?;
        let changed_members = changes
            .keys()
            .filter_map(|path| std::str::from_utf8(path).ok().map(str::to_owned))
            .collect::<BTreeSet<_>>();
        budget
            .include(Stage::Changed, &changed_members)
            .map_err(UpdateError::Limit)?;
        guard.boundary()?;
        self.ensure_engine(slot, published)
            .map_err(UpdateError::Data)?;
        let engine = slot.as_mut().expect("started");
        let changed = changes
            .iter()
            .filter(|(path, change)| engine.applied.get(*path) != Some(&change.sequence))
            .map(|(path, _)| path.clone())
            .collect::<BTreeSet<_>>();
        if !changed.is_empty() {
            guard.boundary()?;
            let pool = resolver_pool::engine_pool(
                self.layer.resolver_threads(),
                self.resolver_waiters.pool_priority(),
            )
            .map_err(UpdateError::Resolve)?;
            note_source_work(&self.root, |work| work.resolutions += 1);
            #[cfg(feature = "test-hooks")]
            refresh_probe::stage("extraction");
            // The changed files are extracted here, all at once on the
            // engine's threads, rather than each when its edit was recorded.
            let extracting = changed.iter().collect::<Vec<_>>();
            let inputs = crate::alloc_trace::install(&pool, || {
                use rayon::prelude::*;
                let carry = crate::alloc_trace::carry();
                extracting
                    .into_par_iter()
                    .map(|path| {
                        guard.file().map_err(UpdateError::from)?;
                        let _label = carry.enter();
                        let change = &changes[path];
                        use change_content::InputError;
                        match change.content.input(&self.root, &stored) {
                            Ok(input) => Ok((path, Some((change.content.get(), input)))),
                            Err(InputError::Rerecord) => Ok((path, None)),
                            Err(InputError::Decode(error)) => {
                                Err(UpdateError::Data(DataError::Damaged(format!(
                                    "changed content record {}: {error}",
                                    String::from_utf8_lossy(path)
                                ))))
                            }
                        }
                    })
                    .collect::<Result<Vec<_>, UpdateError>>()
            })?;
            let rerecord = inputs
                .iter()
                .filter(|(_, input)| input.is_none())
                .map(|(path, _)| (*path).clone())
                .collect::<Vec<_>>();
            if !rerecord.is_empty() {
                // Retry the batch outside the engine lock with a newly
                // recorded state. No input from this pass was applied.
                return Ok(EngineUpdate::Rerecord(rerecord));
            }
            let inputs = inputs.into_iter().map(|(path, input)| {
                let (record, input) = input.expect("all paths were read");
                (path, record, input)
            });
            drop(stored);
            guard.boundary()?;
            #[cfg(feature = "test-hooks")]
            refresh_probe::stage("planning");
            let next = next_inputs(state, &engine.live.inputs, inputs, guard)?;
            budget
                .set_parsed(next.parses.len())
                .map_err(UpdateError::Limit)?;
            let changed_names = changed
                .iter()
                .filter_map(|path| std::str::from_utf8(path).ok().map(str::to_string))
                .collect::<BTreeSet<_>>();
            let cached_as = CacheKey::new();
            engine.live.make_slices(&cached_as);
            let update = engine.live.update_with_budget(
                next,
                &changed_names,
                Some(budget),
                guard,
                &mut work.stats,
                &pool,
            );
            // The engine reads stored parses and resolutions as it goes; a
            // read that failed made it work from an empty one.
            let failures = published.graph.failures();
            if !failures.is_empty() {
                return Err(UpdateError::Data(DataError::Damaged(format!(
                    "reading the stored call graph failed: {}",
                    failures.join("; ")
                ))));
            }
            // The caller drops a partly updated engine after either error,
            // so the next refresh starts again from the publication.
            update?;
            guard.boundary()?;
            #[cfg(feature = "test-hooks")]
            refresh_probe::stage("slices");
            // Only the files this update touched get new slices; every file
            // touched by an earlier update keeps the slice it got then. Each
            // is laid over the publication encoded, as a publication stores
            // it, and the refreshed files keep each resolution encoded, so
            // what an edit resolved again costs its encoded size until the
            // next publication. The slices and encodings are made on the
            // engine's threads: those of the files whose method-call sites
            // were resolved by the update, from what it had decoded for that,
            // and the others here.
            let mut made = engine.live.take_slices();
            let files = work
                .stats
                .touched
                .iter()
                .map(|file| (file, made.remove(file)))
                .collect::<Vec<_>>();
            let (resolved, inputs) = (&engine.live.resolved, &engine.live.inputs);
            let parses = &inputs.parses;
            let made = crate::alloc_trace::install(&pool, || {
                use rayon::prelude::*;
                let carry = crate::alloc_trace::carry();
                files
                    .into_par_iter()
                    .map(|(file, slice)| {
                        guard.file()?;
                        let _label = carry.enter();
                        let (slice, filed, key) = if let Some((slice, filed)) = slice {
                            let key = parses.key(file).expect("its sites were resolved");
                            (slice, Some(filed), key)
                        } else {
                            let (Some(resolution), Some((key, read))) =
                                (resolved.read(file), parses.read(file))
                            else {
                                return Ok((file, None));
                            };
                            let slice =
                                FileSlice::build_checked(file, &key, &read, &resolution, guard)?;
                            let filed = resolved.encoded(file, &key).map(|encoded| {
                                FiledFragment::of(
                                    inputs,
                                    file,
                                    &key,
                                    &read,
                                    &slice,
                                    &resolution,
                                    &resolution.site_dependencies,
                                    encoded.bytes(),
                                )
                            });
                            (PreparedSlice::of(&slice, &key, &cached_as), filed, key)
                        };
                        let Some(resolution) = resolved.encoded(file, &key) else {
                            return Ok((file, None));
                        };
                        let filed = filed.map(Arc::new);
                        let refreshed = RefreshedFile { resolution, filed };
                        Ok((file, Some((slice, refreshed))))
                    })
                    .collect::<Result<Vec<_>, RefreshStop>>()
            })?;
            for file in &work.stats.refiled {
                if let Some(refreshed) = engine.refreshed.replaced.get_mut(file) {
                    refreshed.filed = None;
                }
            }
            for (file, made) in made {
                guard.file()?;
                // The next refresh's budget counts this file in the class
                // this one admitted it to. A file any refresh since the
                // publication resolved in full stays counted as full work.
                if made.is_some() && !budget.full_work(file) {
                    if !engine.refreshed.replaced.contains_key(file) {
                        engine.refreshed.sites_only.insert(file.clone());
                    }
                } else {
                    engine.refreshed.sites_only.remove(file);
                }
                match made {
                    Some((slice, refreshed)) => {
                        engine.overlay.replace_encoded(file, slice);
                        engine.refreshed.removed.remove(file);
                        engine.refreshed.replaced.insert(file.clone(), refreshed);
                    }
                    None => {
                        engine.overlay.remove(file);
                        engine.refreshed.replaced.remove(file);
                        engine.refreshed.removed.insert(file.clone());
                    }
                }
            }
            engine.refreshed.state = engine.live.inputs.state.clone();
            for path in &changed {
                guard.file()?;
                engine.applied.insert(path.clone(), changes[path].sequence);
                let Ok(name) = std::str::from_utf8(path) else {
                    continue;
                };
                match changes[path].content.get() {
                    Extracted::Parse(_, record) => {
                        engine
                            .refreshed
                            .records
                            .insert(name.to_string(), Arc::clone(record));
                    }
                    Extracted::Config(..)
                    | Extracted::Markers(_)
                    | Extracted::GrammarGap(_)
                    | Extracted::ConversionFailed
                    | Extracted::Nothing => {
                        engine.refreshed.records.remove(name);
                    }
                }
            }
            guard.boundary()?;
            note_source_work(&self.root, |work| {
                let live = &engine.live;
                work.decoded_parses = work.decoded_parses.max(live.inputs.parses.decoded_count());
                work.decoded_resolutions =
                    work.decoded_resolutions.max(live.resolved.decoded_count());
            });
            // An update keeps every parse and resolution it decoded. A broad
            // one reads thousands (every file declaring a method named `new`,
            // say), and resolves a thousand again after a widely read change,
            // so past a budget every one that can be decoded again goes: from
            // the publication, or for a resolution an update made, from the
            // encoding it got above. A later update decodes again what it
            // reads. A changed file's decoded parse is an engine input;
            // only its encoded record outlives the engine.
            if engine.live.inputs.parses.decoded_count() > ENGINE_DECODED_FILES {
                engine.live.inputs.parses.release_decoded();
            }
            if engine.live.resolved.decoded_count() > ENGINE_DECODED_FILES {
                engine.live.resolved.release_decoded();
            }
        }
        // A refresh that applied nothing keeps the served graph, and with it
        // any dead-code snapshot already built for it.
        let served =
            (!changed.is_empty()).then(|| (engine.overlay.clone(), engine.refreshed.clone()));
        guard.boundary()?;
        Ok(EngineUpdate::Applied(served))
    }
}

/// Apply the decoded changed inputs to the engine's prior inputs, in path
/// order. Nothing outside the engine needs to own the decoded inputs.
fn next_inputs<'a>(
    state: &CheckoutState,
    previous: &CheckoutInputs,
    inputs: impl IntoIterator<Item = (&'a Vec<u8>, &'a Extracted, ChangeInput)>,
    guard: Option<&RefreshMemory>,
) -> Result<CheckoutInputs, RefreshStop> {
    let mut parses = previous.parses.clone();
    let mut configs = previous.configs.clone();
    let mut gaps = state.skipped_parses().clone();
    for (path, record, input) in inputs {
        guard.file()?;
        gaps.remove(path);
        let Ok(name) = std::str::from_utf8(path) else {
            continue;
        };
        parses.remove(name);
        configs.remove(path);
        match (record, input) {
            (Extracted::Parse(key, _), ChangeInput::Parse(parse)) => {
                parses.insert(name.to_string(), (key.clone(), parse));
            }
            (_, ChangeInput::Config(source)) => {
                configs.insert(path.clone(), source);
            }
            (Extracted::GrammarGap(reason), _) => {
                gaps.insert(path.clone(), reason.clone());
            }
            _ => {}
        }
    }
    Ok(CheckoutInputs::new(
        state
            .clone()
            .with_skipped_parses(gaps)
            .expect("typed gaps name current members"),
        parses,
        configs,
    ))
}
