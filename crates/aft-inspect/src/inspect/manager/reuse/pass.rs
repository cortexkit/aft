use super::super::*;
use super::family;

impl InspectManager {
    pub(in crate::inspect::manager) fn tier2_run_with_reuse_job_result_with_options(
        &self,
        mut job: InspectJob,
        mut options: Tier2ReuseOptions,
        permit_slot: Option<Tier2PermitSlot>,
    ) -> InspectResult {
        let started = Instant::now();
        if inspect_category_is_off(&job.config.inspect, job.category) {
            return InspectResult::success(
                &job,
                InspectScanSuccess {
                    scanned_files: Vec::new(),
                    contributions: Vec::new(),
                    aggregate: serde_json::json!({"off":true,"complete":true}),
                },
                Duration::ZERO,
            );
        }
        self.reuse_starts.fetch_add(1, Ordering::SeqCst);
        panic_tier2_reuse_for_debug(&job);
        if !job.category.is_active() {
            let result = InspectResult::failed(
                &job,
                format!("inspect category '{}' is disabled", job.category),
                started.elapsed(),
            );
            log_tier2_benchmark_category_end(&result);
            return result;
        }
        if !job.category.is_tier2() {
            let result = InspectResult::failed(
                &job,
                format!(
                    "inspect category '{}' is not a Tier 2 category",
                    job.category
                ),
                started.elapsed(),
            );
            log_tier2_benchmark_category_end(&result);
            return result;
        }

        if !job.inspect_writer {
            let result = InspectResult::failed(
                &job,
                "inspect writer capability is unavailable for this read-only cache path",
                started.elapsed(),
            );
            log_tier2_benchmark_category_end(&result);
            return result;
        }

        // A root whose first call graph isn't published yet has nothing to
        // analyse; wait for that build as any exact reader does (the inspect
        // call's own deadline may still answer pending first, naming the call
        // graph), and answer pending only if the graph is still missing.
        if job.category == InspectCategory::DeadCode
            && job.config.indexes.callgraph
            && self.data_layer_dead_code.callgraph_busy(&job.project_root)
        {
            let still_missing = {
                let _waiting = CountedWait::start(&self.dead_code_callgraph_waits);
                self.data_layer_dead_code
                    .wait_for_first_callgraph(&job.project_root)
            };
            if still_missing {
                return callgraph_pending_result(&job, started.elapsed());
            }
        }

        let project_scope = JobScope::for_project(job.project_root.clone());
        self.record_build_progress(&job.key, "enumerating checkout source files");
        // A blocking inspect already has the initial freshness census. Carry it
        // across the worker hop; background jobs collect their own census once.
        let inventory = options
            .inventory
            .take()
            .filter(|inventory| inventory.matches(&job.project_root))
            .unwrap_or_else(|| {
                // The bound index-store checkout already lists the folder's
                // files; walk it only when no checkout can stand in.
                Arc::new(
                    self.data_layer_dead_code
                        .inventory(&job.project_root)
                        .unwrap_or_else(|| {
                            let cancelled = shared_flight::current();
                            crate::inspect::inventory::InspectInventory::collect(
                                &job.project_root,
                                move || !cancelled(),
                            )
                        }),
                )
            });
        let _inventory = inventory.install();
        if shared_flight::cancelled() {
            return InspectResult::failed(
                &job,
                "tier2 pass cancelled before incremental scan",
                started.elapsed(),
            );
        }
        job.scope_files = scope_files(&job.project_root, &project_scope);
        self.record_build_progress(
            &job.key,
            format!("checking cache for {} source files", job.scope_files.len()),
        );
        log_tier2_benchmark_category_start(&job);
        let cache = match self.cache_for_paths(job.inspect_dir.clone(), job.project_root.clone()) {
            Ok(cache) => cache,
            Err(message) => {
                let result = InspectResult::failed(&job, message, started.elapsed());
                log_tier2_benchmark_category_end(&result);
                return result;
            }
        };
        delay_tier2_reuse_for_debug(&job);
        if options.has_force_paths() {
            if let Ok(cached) = load_contribution_freshness(cache.as_ref(), job.category) {
                let (remaining, downgraded) = downgrade_unchanged_forced_paths_with_freshness(
                    &job.project_root,
                    &cached,
                    options.force_rescan_paths.iter().cloned().collect(),
                );
                options.force_rescan_paths = remaining.into_iter().collect();
                if downgraded > 0 {
                    crate::slog_info!(
                        "inspect: {} forced paths downgraded to cached (content unchanged)",
                        downgraded
                    );
                }
            }
        }
        if !options.has_force_paths() {
            if let Ok(Some(success)) = quick_reuse_success(&job, cache.as_ref(), &options) {
                let result = InspectResult::success(&job, success.into_owned(), started.elapsed());
                crate::slog_debug!(
                    "perf tier2 category={} reuse=hit ms={}",
                    job.category,
                    started.elapsed().as_millis()
                );
                log_tier2_benchmark_category_end(&result);
                return result;
            }
        }

        // Automatic scans use the background seed gate to serialize their work.
        // A blocking inspect that proves it needs real work joins the interactive
        // class instead: it never preempts an in-flight build, but it takes a
        // released slot before another maintenance build can extend the wait.
        let interactive_permit_slot = if options.interactive {
            let queued_state = if self.semantic_cold_seed_active.load(Ordering::SeqCst) {
                InspectBuilderState::GatedBySemanticSeed
            } else {
                InspectBuilderState::QueuedBehindColdBuilds
            };
            self.set_builder_state(&job.key, queued_state);
            let Some(permit_slot) = self.acquire_interactive_tier2_permit_slot(&job) else {
                let result = InspectResult::failed(
                    &job,
                    "explicit inspect Tier-2 cold-build admission was cancelled",
                    started.elapsed(),
                );
                log_tier2_benchmark_category_end(&result);
                return result;
            };
            self.set_builder_state(&job.key, InspectBuilderState::Building);
            Some(permit_slot)
        } else {
            None
        };

        let permit_slot = permit_slot.or(interactive_permit_slot);
        let timeout = Duration::from_millis(job.config.inspect.tier2_pass_timeout_ms);
        let (scan_result, timed_out) = run_tier2_pass_with_deadline(
            &job.project_root,
            job.category,
            timeout,
            permit_slot,
            || self.tier2_run_with_reuse_job(&job, &cache, &options),
        );
        let result = if timed_out {
            InspectResult::failed(
                &job,
                format!(
                    "tier2 pass timed out after {}ms and was cancelled",
                    timeout.as_millis()
                ),
                started.elapsed(),
            )
        } else {
            match scan_result {
                Ok(success) => {
                    InspectResult::success(&job, success.into_owned(), started.elapsed())
                }
                Err(Tier2RunError::Failed(message)) => {
                    InspectResult::failed(&job, message, started.elapsed())
                }
                Err(Tier2RunError::CallgraphBusy) => {
                    callgraph_pending_result(&job, started.elapsed())
                }
            }
        };
        // Always-on perf line: a full (reuse=miss) scan is the expensive path —
        // for dead_code it includes store snapshot projection plus the scanner.
        // ms here lets us attribute background CPU bursts to a specific category from the log.
        crate::slog_info!(
            "perf tier2 category={} reuse=miss ms={}",
            job.category,
            started.elapsed().as_millis()
        );
        log_tier2_benchmark_category_end(&result);
        result
    }

    pub(in crate::inspect::manager) fn tier2_reuse_job(
        &self,
        snapshot: InspectSnapshot,
        category: InspectCategory,
        callgraph_snapshot: Option<Arc<CallgraphSnapshot>>,
    ) -> InspectJob {
        InspectJob {
            job_id: self.next_job_id.fetch_add(1, Ordering::Relaxed),
            key: JobKey::for_project_category(category),
            category,
            scope_files: Vec::new(),
            project_root: snapshot.project_root,
            inspect_dir: snapshot.inspect_dir,
            config: snapshot.config,
            symbol_cache: snapshot.symbol_cache,
            inspect_writer: snapshot.inspect_writer,
            callgraph_writer: snapshot.callgraph_writer,
            callgraph_snapshot,
        }
    }

    /// Dead code for `job`'s scope files over `snapshot`, which carries the
    /// data layer's call graph: read from the dead-code graph kept for the
    /// graph's publication, or worked out from the files' stored facts. The
    /// per-file facts the inspect cache holds are not read.
    pub(in crate::inspect::manager) fn data_layer_dead_code_aggregate(
        &self,
        job: &InspectJob,
        snapshot: &CallgraphSnapshot,
    ) -> Result<Value, String> {
        let started = Instant::now();
        let public_api_files =
            crate::inspect::scanners::dead_code::collect_public_api_files(&job.project_root);
        let roles = crate::inspect::entry_points::resolve_project_roles(&job.project_root);
        let mut timings = Vec::new();
        let oxc = |files: &[PathBuf]| self.oxc_result_for_scan(job, files, &[]);
        let mut aggregate = crate::inspect::scanners::dead_code::section::aggregate_from_view(
            job,
            snapshot,
            &oxc,
            &public_api_files,
            &roles,
            &mut timings,
            crate::inspect::scanners::dead_code::section::Use::Kept(Some(
                self.stale_rollups.dead_code(),
            )),
            None,
        )?;
        crate::inspect::job::attach_dead_code_language_coverage(&mut aggregate, &job.scope_files);
        crate::slog_info!(
            "perf tier2_dead_code_rollup: root={} files={} ms={} phases={}",
            job.project_root.display(),
            job.scope_files.len(),
            started.elapsed().as_millis(),
            timings
                .iter()
                .map(|(label, value)| format!("{label}={value:.0}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        Ok(aggregate)
    }

    /// Scans expected files with missing dead-code facts using the attached
    /// call graph. Returns the new contribution-set hash if it stored facts.
    /// A file that vanished between listing and scanning may still have no
    /// facts; the rollup skips and logs it.
    pub(in crate::inspect::manager) fn fill_missing_dead_code_facts(
        &self,
        aggregate_job: &InspectJob,
        cache: &InspectCache,
        expected_files: &BTreeMap<String, PathBuf>,
        contributions: &[FileContribution],
    ) -> Result<Option<String>, String> {
        let missing = dead_code_files_without_facts(
            &aggregate_job.project_root,
            expected_files,
            contributions,
        );
        if missing.is_empty() {
            return Ok(None);
        }
        let mut fill_job = aggregate_job.clone();
        fill_job.job_id = self.next_job_id.fetch_add(1, Ordering::Relaxed);
        fill_job.scope_files = missing.clone();
        let oxc_result = self.oxc_result_for_scan(&fill_job, &fill_job.scope_files, &missing)?;
        let filled = self
            .scan_facts_with_file_progress(&fill_job, oxc_result.as_ref())
            .outcome
            .map_err(|message| {
                format!("dead_code scan of files without facts failed: {message}")
            })?;
        let still_missing = missing.len().saturating_sub(filled.contributions.len());
        if still_missing > 0 {
            crate::slog_warn!(
                "tier2 dead_code: {still_missing} of {} files produced no dead-code facts after a rescan; rolling up without them",
                missing.len()
            );
        }
        if filled.contributions.is_empty() {
            return Ok(None);
        }
        let (hash, _timings) = cache
            .apply_contribution_updates_for_config(
                aggregate_job.category,
                Tier2ContributionUpdates {
                    upserts: filled.contributions,
                    ..Tier2ContributionUpdates::default()
                },
                aggregate_job.config.as_ref(),
            )
            .map_err(|error| error.to_string())?;
        Ok(Some(hash))
    }

    #[allow(clippy::too_many_lines)]
    pub(in crate::inspect::manager) fn tier2_run_with_reuse_job(
        &self,
        job: &InspectJob,
        cache: &InspectCache,
        options: &Tier2ReuseOptions,
    ) -> Result<SharedTier2Success, Tier2RunError> {
        let mut phases = Tier2PhaseTimings::default();
        self.record_build_progress(
            &job.key,
            format!(
                "verifying freshness of {} source files",
                job.scope_files.len()
            ),
        );
        phases.projection_skip_reason = Some(if job.category != InspectCategory::DeadCode {
            "not_required"
        } else if job.callgraph_snapshot.is_some() {
            "provided_snapshot"
        } else {
            "aggregate_reused"
        });
        let phase_started = Instant::now();
        let cached_records = load_contribution_freshness(cache, job.category)?;
        let current_by_relative = current_project_files(&job.project_root, &job.scope_files);
        // Every file in the walked scope (the same `.aftignore`-aware walk
        // that defines `scope_files`) gets a dead-code contribution whenever it
        // is scanned with a call graph, including empty, unparseable,
        // generated and unsupported-language files.
        let expected_dead_code_files = if job.category == InspectCategory::DeadCode {
            current_by_relative.clone()
        } else {
            BTreeMap::new()
        };
        let cached_relative = cached_records
            .iter()
            .map(freshness_record_relative_key)
            .collect::<BTreeSet<_>>();
        let force_relative = forced_relative_paths(job, &options.force_rescan_paths);
        let cold_cache = cached_relative.is_empty();
        #[cfg(debug_assertions)]
        let debug_cold_cache = cold_cache;

        let mut updates = Tier2ContributionUpdates::default();
        let mut scan_by_relative = BTreeMap::<String, PathBuf>::new();
        let require_callgraph_refresh =
            if job.category == InspectCategory::DeadCode && options.require_callgraph_snapshot {
                !cache
                    .get_aggregated_shared(&job.key, Some(job.config.as_ref()))
                    .map_err(|error| error.to_string())?
                    .is_some_and(|aggregate| {
                        aggregate
                            .get("callgraph_available")
                            .and_then(Value::as_bool)
                            == Some(true)
                    })
            } else {
                false
            };
        let mut callgraph_refresh_paths = options
            .force_rescan_paths
            .iter()
            .filter(|path| callgraph_store_indexes_path(path))
            .cloned()
            .collect::<BTreeSet<_>>();
        if require_callgraph_refresh {
            callgraph_refresh_paths.extend(
                current_by_relative
                    .values()
                    .filter(|path| callgraph_store_indexes_path(path))
                    .cloned(),
            );
        }
        let mut aggregate_job = job.clone();

        let census = crate::inspect::inventory::current(&job.project_root);
        for record in cached_records {
            if crate::executor::current_job_cancelled() {
                return Err("tier2 pass cancelled during freshness scan"
                    .to_string()
                    .into());
            }
            let relative = freshness_record_relative_key(&record);
            let relative_path = PathBuf::from(&relative);
            let Some(current_file) = current_by_relative.get(&relative) else {
                updates.deletes.push(relative_path);
                insert_callgraph_refresh_path(
                    &mut callgraph_refresh_paths,
                    job.project_root.join(&relative),
                );
                continue;
            };

            if force_relative.contains(&relative) {
                updates.deletes.push(relative_path);
                scan_by_relative.insert(relative, current_file.clone());
                insert_callgraph_refresh_path(&mut callgraph_refresh_paths, current_file.clone());
                continue;
            }

            let absolute = job.project_root.join(&record.file_path);
            match verify_contribution_in_census(census.as_deref(), &absolute, &record.freshness) {
                ContributionFreshness::Fresh {
                    metadata_changed,
                    freshness,
                } => {
                    if metadata_changed {
                        updates.metadata_updates.push((relative_path, freshness));
                    }
                }
                ContributionFreshness::Stale => {
                    updates.deletes.push(relative_path);
                    scan_by_relative.insert(relative, current_file.clone());
                    insert_callgraph_refresh_path(
                        &mut callgraph_refresh_paths,
                        current_file.clone(),
                    );
                }
                ContributionFreshness::Deleted => {
                    updates.deletes.push(relative_path);
                    insert_callgraph_refresh_path(
                        &mut callgraph_refresh_paths,
                        job.project_root.join(&record.file_path),
                    );
                }
            }
        }

        for (relative, file) in &current_by_relative {
            if !cached_relative.contains(relative) {
                scan_by_relative.insert(relative.clone(), file.clone());
                if !cold_cache {
                    insert_callgraph_refresh_path(&mut callgraph_refresh_paths, file.clone());
                }
            }
        }
        let mut scan_files = scan_by_relative.into_values().collect::<Vec<_>>();
        let family_store = (!scan_files.is_empty())
            .then(|| self.data_layer_dead_code.inspect_facts(&job.project_root))
            .flatten();
        if let Some(store) = &family_store {
            family::reuse(store, job, &mut scan_files, &mut updates.upserts);
        }
        phases.freshness = phase_started.elapsed();

        let force_reparse_files = scan_files.clone();
        let callgraph_refresh_files = callgraph_refresh_paths.into_iter().collect::<Vec<_>>();
        let dead_code_callgraph_refresh =
            job.category == InspectCategory::DeadCode && !callgraph_refresh_files.is_empty();
        if crate::executor::current_job_cancelled() {
            return Err("tier2 pass cancelled before incremental scan"
                .to_string()
                .into());
        }
        if !scan_files.is_empty() {
            let mut scan_job = job.clone();
            scan_job.job_id = self.next_job_id.fetch_add(1, Ordering::Relaxed);
            scan_job.scope_files = scan_files.clone();
            if scan_job.category == InspectCategory::DeadCode
                && scan_job.callgraph_snapshot.is_none()
            {
                self.record_build_progress(
                    &job.key,
                    "waiting for or projecting the checkout call graph",
                );
                let snapshot_started = Instant::now();
                match self.build_tier2_callgraph_snapshot_with_refresh_and_verdict(
                    &scan_job,
                    options.allow_callgraph_cold_build,
                    options.require_callgraph_snapshot,
                    &callgraph_refresh_files,
                )? {
                    Some((snapshot, verdict, projection_cost)) => {
                        scan_job.callgraph_snapshot = Some(snapshot);
                        phases.projection = Some(verdict);
                        phases.projection_cost += projection_cost;
                    }
                    None => phases.projection_skip_reason = Some("no_callgraph"),
                }
                phases.snapshot += snapshot_started.elapsed();
            }
            aggregate_job.callgraph_snapshot = scan_job.callgraph_snapshot.clone();
            #[cfg(debug_assertions)]
            cold_cache_test_delay(debug_cold_cache, std::thread::sleep);
            let scan_started = Instant::now();
            self.record_build_progress(
                &job.key,
                format!(
                    "scanning {} changed files ({} source files total)",
                    scan_files.len(),
                    job.scope_files.len()
                ),
            );
            let oxc_result =
                self.oxc_result_for_scan(&scan_job, &scan_job.scope_files, &force_reparse_files)?;
            let scan_result = self.scan_facts_with_file_progress(&scan_job, oxc_result.as_ref());
            phases.scan += scan_started.elapsed();
            phases.scanned_files += scan_files.len();
            let scan_success = scan_result.outcome.map_err(|message| {
                format!("{} incremental scan failed: {message}", job.category)
            })?;
            if let Some(store) = &family_store {
                family::remember(store, &scan_job, &scan_success.contributions);
            }
            updates.upserts.extend(scan_success.contributions);
        }

        let has_updates = !updates.upserts.is_empty()
            || !updates.deletes.is_empty()
            || !updates.metadata_updates.is_empty();
        if !has_updates && !dead_code_callgraph_refresh {
            if let Some(aggregate) = cache
                .get_aggregated_shared(&job.key, Some(job.config.as_ref()))
                .map_err(|error| error.to_string())?
            {
                if cached_tier2_aggregate_usable(job.category, options, &aggregate) {
                    cache
                        .touch_tier2_last_full_run(job.category)
                        .map_err(|error| error.to_string())?;
                    phases.log(job.category, &job.project_root);
                    return Ok(SharedTier2Success {
                        scanned_files: scan_files,
                        contributions: Vec::new(),
                        aggregate,
                    });
                }
            }
        }

        let db_started = Instant::now();
        self.record_build_progress(&job.key, "assembling and storing analysis results");
        let mut contribution_set_hash = if has_updates {
            let (hash, db_timings) = cache
                .apply_contribution_updates_for_config(job.category, updates, job.config.as_ref())
                .map_err(|error| error.to_string())?;
            phases.add_db_timings(db_timings);
            hash
        } else {
            cache
                .contribution_set_hash_for_config(job.category, job.config.as_ref())
                .map_err(|error| error.to_string())?
        };
        phases.db = db_started.elapsed();

        if !dead_code_callgraph_refresh {
            if let Some(aggregate) = cache
                .load_aggregate_if_hash_matches(job.category, &contribution_set_hash)
                .map_err(|error| error.to_string())?
            {
                if cached_tier2_aggregate_usable(job.category, options, &aggregate) {
                    cache
                        .touch_tier2_last_full_run(job.category)
                        .map_err(|error| error.to_string())?;
                    phases.log(job.category, &job.project_root);
                    return Ok(SharedTier2Success {
                        scanned_files: scan_files,
                        contributions: if options.return_contributions {
                            load_contributions(cache, job)?
                        } else {
                            Vec::new()
                        },
                        aggregate,
                    });
                }
            }
        }

        if crate::executor::current_job_cancelled() {
            return Err("tier2 pass cancelled before projection refresh"
                .to_string()
                .into());
        }
        let refresh_dead_code_facts = if job.category == InspectCategory::DeadCode {
            dead_code_contributions_need_fact_refresh(cache, job)?
        } else {
            false
        };
        let refresh_unused_exports_facts = if job.category == InspectCategory::UnusedExports {
            unused_exports_contributions_need_fact_refresh(cache, job)?
        } else {
            false
        };
        let refresh_duplicates_facts = if job.category == InspectCategory::Duplicates {
            duplicates_contributions_need_fact_refresh(cache, job)?
        } else {
            false
        };
        if refresh_dead_code_facts || refresh_unused_exports_facts || refresh_duplicates_facts {
            // Raw-facts contributions can be rolled up after manifest/resolver
            // edits without re-reading source. Only legacy verdict-bearing or
            // facts-version-mismatched caches need a one-time full refresh before
            // verdicts/roots can be recomputed globally.
            let full_scan_files = current_by_relative.into_values().collect::<Vec<_>>();
            if !full_scan_files.is_empty() {
                let mut rescan_job = job.clone();
                rescan_job.job_id = self.next_job_id.fetch_add(1, Ordering::Relaxed);
                rescan_job.scope_files = full_scan_files.clone();
                if rescan_job.category == InspectCategory::DeadCode
                    && rescan_job.callgraph_snapshot.is_none()
                {
                    let snapshot_started = Instant::now();
                    match self.build_tier2_callgraph_snapshot_with_refresh_and_verdict(
                        &rescan_job,
                        options.allow_callgraph_cold_build,
                        options.require_callgraph_snapshot,
                        &callgraph_refresh_files,
                    )? {
                        Some((snapshot, verdict, projection_cost)) => {
                            rescan_job.callgraph_snapshot = Some(snapshot);
                            phases.projection = Some(verdict);
                            phases.projection_cost += projection_cost;
                        }
                        None => phases.projection_skip_reason = Some("no_callgraph"),
                    }
                    phases.snapshot += snapshot_started.elapsed();
                }
                let scan_started = Instant::now();
                let oxc_result = self.oxc_result_for_scan(
                    &rescan_job,
                    &rescan_job.scope_files,
                    &force_reparse_files,
                )?;
                let scan_result =
                    self.scan_facts_with_file_progress(&rescan_job, oxc_result.as_ref());
                phases.scan += scan_started.elapsed();
                phases.scanned_files += full_scan_files.len();
                let scan_success = scan_result.outcome.map_err(|message| {
                    format!(
                        "{} full rescan after entry-point cache miss failed: {message}",
                        job.category
                    )
                })?;
                if let Some(store) = &family_store {
                    family::remember(store, &rescan_job, &scan_success.contributions);
                }
                let rescan_updates = Tier2ContributionUpdates {
                    upserts: scan_success.contributions,
                    ..Tier2ContributionUpdates::default()
                };
                let db_started = Instant::now();
                let (hash, db_timings) = cache
                    .apply_contribution_updates_for_config(
                        job.category,
                        rescan_updates,
                        job.config.as_ref(),
                    )
                    .map_err(|error| error.to_string())?;
                contribution_set_hash = hash;
                phases.add_db_timings(db_timings);
                phases.db += db_started.elapsed();
                aggregate_job.callgraph_snapshot = rescan_job.callgraph_snapshot.clone();
                scan_files = full_scan_files;

                if !dead_code_callgraph_refresh {
                    if let Some(aggregate) = cache
                        .load_aggregate_if_hash_matches(job.category, &contribution_set_hash)
                        .map_err(|error| error.to_string())?
                    {
                        if cached_tier2_aggregate_usable(job.category, options, &aggregate) {
                            cache
                                .touch_tier2_last_full_run(job.category)
                                .map_err(|error| error.to_string())?;
                            phases.log(job.category, &job.project_root);
                            return Ok(SharedTier2Success {
                                scanned_files: scan_files,
                                contributions: if options.return_contributions {
                                    load_contributions(cache, job)?
                                } else {
                                    Vec::new()
                                },
                                aggregate,
                            });
                        }
                    }
                }
            }
        }

        if crate::executor::current_job_cancelled() {
            return Err("tier2 pass cancelled before aggregate projection"
                .to_string()
                .into());
        }
        if aggregate_job.category == InspectCategory::DeadCode
            && aggregate_job.callgraph_snapshot.is_none()
        {
            let snapshot_started = Instant::now();
            match self.build_tier2_callgraph_snapshot_with_refresh_and_verdict(
                &aggregate_job,
                options.allow_callgraph_cold_build,
                options.require_callgraph_snapshot,
                &callgraph_refresh_files,
            )? {
                Some((snapshot, verdict, projection_cost)) => {
                    aggregate_job.callgraph_snapshot = Some(snapshot);
                    phases.projection = Some(verdict);
                    phases.projection_cost += projection_cost;
                }
                None => phases.projection_skip_reason = Some("no_callgraph"),
            }
            phases.snapshot += snapshot_started.elapsed();
        }
        if aggregate_job.category == InspectCategory::DeadCode
            && aggregate_job.callgraph_snapshot.is_none()
        {
            if options.require_callgraph_snapshot {
                if let Some(reason) = callgraph_path_identity_gap(job)? {
                    return Ok(SharedTier2Success {
                        scanned_files: scan_files,
                        contributions: Vec::new(),
                        aggregate: Arc::new(crate::inspect::scanners::dead_code::callgraph_unavailable_aggregate_with_reason(
                            job.scope_files.len(),
                            Some(&reason),
                        )),
                    });
                }
            }
            // A borrow-only root (a worktree reading the main checkout's
            // stores) cannot build the call graph dead code needs, so retrying
            // cannot help. Return an unavailable result that names this cause
            // and carries no count, so it is not mistaken for zero dead code.
            if job.config.indexes.callgraph && job_is_borrow_only(job) {
                return Ok(SharedTier2Success {
                    scanned_files: scan_files,
                    contributions: Vec::new(),
                    aggregate: Arc::new(
                        crate::inspect::scanners::dead_code::borrow_only_unavailable_aggregate(
                            job.scope_files.len(),
                        ),
                    ),
                });
            }
            if options.require_callgraph_snapshot {
                return Err(format!(
                    "tier2 dead_code aggregate did not complete; builder_state={}",
                    self.builder_state_detail_for_job(job)
                )
                .into());
            }
        }
        let rollup_started = Instant::now();
        if crate::executor::current_job_cancelled() {
            return Err("tier2 pass cancelled before rollup".to_string().into());
        }
        // Dead code over the data layer's call graph is worked out from the
        // graph and the facts its content records store; the per-file facts
        // the inspect cache holds only keep track of which files changed.
        let data_layer_dead_code = aggregate_job.category == InspectCategory::DeadCode
            && aggregate_job
                .callgraph_snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.data_layer.is_some());
        let mut contributions = if data_layer_dead_code && !options.return_contributions {
            Vec::new()
        } else {
            load_contributions(cache, &aggregate_job)?
        };
        if aggregate_job.category == InspectCategory::DeadCode
            && aggregate_job.callgraph_snapshot.is_some()
            && !data_layer_dead_code
        {
            // Files scanned while no call graph was ready produce no dead-code
            // facts. If the graph became ready before this rollup, rolling up
            // the partial set would report those files' findings as absent (an
            // empty set reads as zero dead code). Scan the missing files now,
            // with the graph this rollup uses, so the result is complete and a
            // pass can never stay incomplete.
            let filled = self.fill_missing_dead_code_facts(
                &aggregate_job,
                cache,
                &expected_dead_code_files,
                &contributions,
            )?;
            if let Some(hash) = filled {
                contribution_set_hash = hash;
                contributions = load_contributions(cache, &aggregate_job)?;
            }
        }
        let aggregate = if data_layer_dead_code {
            let snapshot = aggregate_job
                .callgraph_snapshot
                .as_deref()
                .expect("checked dead-code snapshot");
            self.data_layer_dead_code_aggregate(&aggregate_job, snapshot)?
        } else if aggregate_job.category == InspectCategory::DeadCode
            && aggregate_job.callgraph_snapshot.is_some()
        {
            let snapshot = aggregate_job
                .callgraph_snapshot
                .as_deref()
                .expect("checked dead-code snapshot");
            let public_api_files =
                crate::inspect::scanners::dead_code::collect_public_api_files(&job.project_root);
            let roles = crate::inspect::entry_points::resolve_project_roles(&job.project_root);
            // Recompute liveness against this checkout's whole graph, not
            // against the inputs that produced an earlier rollup.
            let mut aggregate =
                crate::inspect::scanners::dead_code::aggregate_dead_code_contributions_with_snapshot(
                    &job.project_root,
                    snapshot,
                    &contributions,
                    &public_api_files,
                    &roles,
                    None,
                );
            crate::inspect::job::attach_dead_code_language_coverage(
                &mut aggregate,
                &job.scope_files,
            );
            aggregate
        } else {
            roll_up_tier2_contributions(&aggregate_job, &contributions)
        };
        if crate::executor::current_job_cancelled() {
            return Err("tier2 pass cancelled after rollup".to_string().into());
        }
        let aggregate = Arc::new(aggregate);
        cache
            .store_tier2_aggregate(
                job.key.clone(),
                &contribution_set_hash,
                Arc::clone(&aggregate),
            )
            .map_err(|error| error.to_string())?;
        phases.rollup = rollup_started.elapsed();
        // The cost estimates predict today's store projections; a snapshot
        // from the data layer costs something else and is left out of them.
        if let Some(verdict) = phases
            .projection
            .filter(|verdict| *verdict != DATA_LAYER_SNAPSHOT)
        {
            self.observe_callgraph_projection_cost(
                &job.project_root,
                verdict,
                projection_estimator_duration(&phases),
            );
        }
        phases.log(job.category, &job.project_root);

        Ok(SharedTier2Success {
            scanned_files: scan_files,
            // Facts are already persisted. Move them only to direct readers, not aggregate-only completion.
            contributions: if options.return_contributions {
                contributions
            } else {
                Vec::new()
            },
            aggregate,
        })
    }
}
