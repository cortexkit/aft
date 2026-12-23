use super::*;
use crate::inspect::cache::{ReadonlyInspectCache, ResultsVersion};
use crate::inspect::entry_points::{resolve_entry_points, resolve_project_roles, ProjectRoles};
use crate::inspect::rollup_reads::{self, ReadSet};
use crate::inspect::scanners::dead_code::section::LastRead;
use aft_base::file_identity::{self, FileIdentity};

/// Whole-project results worked out from the stored rows of one checkout, kept
/// between scoped requests. A request filters them to its scope, whether it
/// reports them as current or as the last complete result.
#[derive(Default)]
pub(super) struct StaleRollups {
    checkout: Mutex<Option<Checkout>>,
    /// Dead code depends on the published call graph rather than on the stored
    /// rows, so its result has a key of its own.
    dead_code: LastRead,
    #[cfg(test)]
    disabled: bool,
}

struct Checkout {
    reader: Arc<ReadonlyInspectCache>,
    identity: FileIdentity,
    version: Option<ResultsVersion>,
    entries: HashMap<InspectCategory, Arc<Entry>>,
}

struct Stamp {
    reader: Arc<ReadonlyInspectCache>,
    version: ResultsVersion,
}

struct Entry {
    inputs: Inputs,
    live_reads: ReadSet,
    payload: Value,
    estimated_bytes: u64,
}

#[derive(PartialEq, Eq)]
enum Inputs {
    UnusedExports(UnusedExportsInputs),
    Complexity(ProjectRoles),
    Duplicates(Vec<[String; 2]>),
    Cycles,
}

#[derive(PartialEq, Eq)]
pub(super) struct UnusedExportsInputs {
    relative_public_api_files: BTreeSet<String>,
    pub(super) public_api_files: Vec<PathBuf>,
    pub(super) executable_root_exports: BTreeMap<PathBuf, BTreeSet<String>>,
    warnings: Vec<String>,
    roles: ProjectRoles,
}

impl UnusedExportsInputs {
    pub(super) fn read(root: &Path) -> Self {
        // The resolver can discover new roots without a contribution update.
        // Reuse the discovery result for both public API filtering and liveness.
        let entry_points = resolve_entry_points(root);
        Self {
            relative_public_api_files: entry_points.public_api_files_relative(root),
            public_api_files: entry_points.public_api_files(),
            executable_root_exports: entry_points.executable_root_exports(),
            warnings: entry_points.warnings().to_vec(),
            roles: resolve_project_roles(root),
        }
    }

    pub(super) fn summary(&self) -> (&BTreeSet<String>, &[String], &ProjectRoles) {
        (&self.relative_public_api_files, &self.warnings, &self.roles)
    }
}

impl Checkout {
    fn matches(&self, stamp: &Stamp) -> bool {
        self.version == Some(stamp.version) && Arc::ptr_eq(&self.reader, &stamp.reader)
    }
}

impl Stamp {
    fn is_current(&self) -> bool {
        self.reader.results_version().ok() == Some(self.version)
    }
}

impl StaleRollups {
    pub(super) fn clear(&self) {
        if let Ok(mut checkout) = self.checkout.lock() {
            *checkout = None;
        }
        self.dead_code.clear();
    }

    pub(super) fn dead_code(&self) -> &LastRead {
        &self.dead_code
    }

    pub(super) fn estimated_bytes(&self) -> u64 {
        let rows = self.checkout.try_lock().map_or(0, |checkout| {
            checkout.as_ref().map_or(0, |checkout| {
                checkout
                    .entries
                    .values()
                    .map(|entry| entry.estimated_bytes)
                    .sum()
            })
        });
        rows.saturating_add(self.dead_code.estimated_bytes())
    }

    fn stamp(&self, cache: &Arc<ReadonlyInspectCache>) -> Option<Stamp> {
        #[cfg(test)]
        if self.disabled {
            return None;
        }
        let (_, identity) = file_identity::metadata(cache.sqlite_path()).ok()?;
        if identity == FileIdentity::Unavailable {
            return None;
        }
        let mut slot = self.checkout.lock().ok()?;
        let checkout = slot.get_or_insert_with(|| Checkout {
            reader: Arc::clone(cache),
            identity,
            version: None,
            entries: HashMap::new(),
        });
        if checkout.reader.sqlite_path() != cache.sqlite_path()
            || checkout.reader.project_root() != cache.project_root()
            || checkout.identity != identity
        {
            *checkout = Checkout {
                reader: Arc::clone(cache),
                identity,
                version: None,
                entries: HashMap::new(),
            };
        }

        // SQLite's own commit count compares only on the same connection. Keep a
        // read-only observer for this generation so writes from any connection
        // invalidate the memo, including contribution-only and foreign writes.
        let version = checkout.reader.results_version().ok()?;
        if checkout.version != Some(version) {
            checkout.version = Some(version);
            checkout.entries.clear();
        }
        Some(Stamp {
            reader: Arc::clone(&checkout.reader),
            version,
        })
    }

    fn get(&self, stamp: &Stamp, category: InspectCategory) -> Option<Arc<Entry>> {
        let slot = self.checkout.lock().ok()?;
        let checkout = slot.as_ref().filter(|checkout| checkout.matches(stamp))?;
        checkout.entries.get(&category).cloned()
    }

    fn insert(&self, stamp: &Stamp, category: InspectCategory, entry: Entry) {
        if let Ok(mut slot) = self.checkout.lock() {
            if let Some(checkout) = slot.as_mut().filter(|checkout| checkout.matches(stamp)) {
                if stamp.is_current() {
                    checkout.entries.insert(category, Arc::new(entry));
                }
            }
        }
    }

    fn scoped_payload(
        &self,
        stamp: &Stamp,
        snapshot: &InspectSnapshot,
        category: InspectCategory,
        cache: &ReadonlyInspectCache,
        scope: &JobScope,
    ) -> Result<Value, String> {
        let inputs = match category {
            InspectCategory::UnusedExports => {
                Inputs::UnusedExports(UnusedExportsInputs::read(&snapshot.project_root))
            }
            InspectCategory::Complexity => {
                Inputs::Complexity(resolve_project_roles(&snapshot.project_root))
            }
            InspectCategory::Duplicates => {
                Inputs::Duplicates(snapshot.config.inspect.duplicates.expected_mirrors.clone())
            }
            InspectCategory::Cycles => Inputs::Cycles,
            _ => unreachable!("only rollups with known live inputs are memoized"),
        };
        if let Some(entry) = self.get(stamp, category) {
            if entry.inputs == inputs && entry.live_reads.is_current() && stamp.is_current() {
                return Ok(filter_payload_for_scope(entry.payload.clone(), scope));
            }
        }

        let project_scope = JobScope::for_project(snapshot.project_root.clone());
        let job = scoped_tier2_rollup_job(None, snapshot, category, &project_scope)
            .map_err(|error| error.to_string())?;
        let contributions = load_contributions(cache, &job)?;
        let (payload, live_reads) = ReadSet::capture(|| {
            // Cycles normalizes the checkout before constructing paths for OXC.
            let _ = rollup_reads::canonicalize(&snapshot.project_root);
            match &inputs {
                Inputs::UnusedExports(inputs) => {
                    roll_up_unused_exports_with_inputs(&job, &contributions, None, inputs)
                }
                Inputs::Complexity(roles) => {
                    crate::inspect::scanners::complexity::aggregate_cached_complexity(
                        &contributions,
                        None,
                        roles,
                    )
                }
                Inputs::Cycles | Inputs::Duplicates(_) => {
                    roll_up_tier2_contributions(&job, &contributions)
                }
            }
        });
        let scoped = filter_payload_for_scope(payload.clone(), scope);
        let estimated_bytes =
            crate::memory::estimated_json_bytes(&payload) + live_reads.estimated_bytes();
        self.insert(
            stamp,
            category,
            Entry {
                inputs,
                live_reads,
                payload,
                estimated_bytes,
            },
        );
        Ok(scoped)
    }

    /// Whether `category`'s result depends only on the stored rows and on live
    /// inputs an [`Entry`] can check. Dead code also reads live callgraph
    /// readiness, liveness and language coverage; those inputs do not share the
    /// inspect cache's lifecycle, so [`Self::dead_code`] keeps its result.
    fn supports(category: InspectCategory) -> bool {
        matches!(
            category,
            InspectCategory::UnusedExports
                | InspectCategory::Cycles
                | InspectCategory::Duplicates
                | InspectCategory::Complexity
        )
    }

    /// `outcome`'s project payload narrowed to `scope`. `None` when the memo
    /// cannot answer and the caller has to work the result out itself.
    pub(super) fn scoped_outcome(
        &self,
        outcome: &JobOutcome,
        snapshot: &InspectSnapshot,
        category: InspectCategory,
        cache: &Arc<ReadonlyInspectCache>,
        scope: &JobScope,
    ) -> Option<JobOutcome> {
        if scope.is_project_wide() || !Self::supports(category) {
            return None;
        }
        let (project_payload, in_flight) = match outcome {
            JobOutcome::Fresh { payload } => (payload, None),
            JobOutcome::Stale {
                cached: Some(payload),
                in_flight,
            } => (payload, Some(*in_flight)),
            _ => return None,
        };
        if project_payload["status"] == "pending" {
            return None;
        }
        let stamp = self.stamp(cache)?;
        Some(
            match (
                self.scoped_payload(&stamp, snapshot, category, cache, scope),
                in_flight,
            ) {
                (Ok(payload), None) => JobOutcome::Fresh { payload },
                (Ok(payload), Some(in_flight)) => JobOutcome::Stale {
                    cached: Some(payload),
                    in_flight,
                },
                (Err(message), _) => JobOutcome::Failed { message },
            },
        )
    }
}

impl InspectManager {
    /// Keep unfinished analysis separate from current findings. Cached rows are
    /// shown only inside a labelled stale result, never as a verified count.
    pub fn tier2_incomplete_payload(
        &self,
        snapshot: &InspectSnapshot,
        category: InspectCategory,
        scope: &JobScope,
        kind: &str,
        reason: String,
    ) -> Value {
        self.tier2_incomplete_payload_at(snapshot, category, scope, kind, reason, unix_now_secs)
    }

    fn tier2_incomplete_payload_at(
        &self,
        snapshot: &InspectSnapshot,
        category: InspectCategory,
        scope: &JobScope,
        kind: &str,
        mut reason: String,
        now: impl FnOnce() -> u64,
    ) -> Value {
        let key = JobKey::for_project_category(category);
        let mut payload = json!({"unavailable": true, "complete": false});
        if let Ok(states) = self.builder_states.lock() {
            if let Some(entry) = states.get(&key).filter(|entry| entry.is_in_flight()) {
                let estimate = self
                    .completed_build_durations
                    .lock()
                    .ok()
                    .and_then(|durations| durations.get(&category).copied())
                    .map(|duration| {
                        duration
                            .saturating_sub(entry.started_at.elapsed())
                            .as_millis() as u64
                    });
                let estimate_text = estimate.map_or_else(
                    || "estimate unavailable (no completed build in this session)".to_string(),
                    |ms| format!("estimated remaining {ms}ms (based on the last completed build; not a deadline)"),
                );
                reason = format!(
                    "{}; progress: {}; {estimate_text}",
                    if kind == "view_pending" {
                        reason
                    } else {
                        entry.detail()
                    },
                    entry.progress
                );
                payload["building"] = json!({
                    "state": entry.state.unwrap().as_str(), "started_at": entry.started_unix,
                    "elapsed_ms": entry.started_at.elapsed().as_millis() as u64,
                    "progress": entry.progress, "estimated_remaining_ms": estimate,
                    "estimate_basis": "last completed build in this session; unavailable on cold start"
                });
            }
        }
        if let Some((cached, generated_at, age)) =
            self.last_complete(snapshot, category, scope, now)
        {
            payload["last_complete"] = json!({
                "stale": true, "generated_at": generated_at, "age_s": age, "payload": cached
            });
            reason.push_str(&format!(
                "; last complete result is stale (age_s={})",
                age.map_or_else(|| "unknown".into(), |age| age.to_string())
            ));
        }
        payload["gaps"] = json!([{"kind": kind, "reason": reason}]);
        payload
    }

    fn last_complete(
        &self,
        snapshot: &InspectSnapshot,
        category: InspectCategory,
        scope: &JobScope,
        now: impl FnOnce() -> u64,
    ) -> Option<(Value, Option<i64>, Option<u64>)> {
        // This cache belongs to the checkout, not its artifact owner. Do not
        // substitute a sibling checkout's aggregate when it is absent.
        let cache = Arc::new(
            InspectCache::open_readonly(
                snapshot.inspect_dir.clone(),
                snapshot.project_root.clone(),
            )
            .ok()??,
        );
        let stamp = (!scope.is_project_wide() && StaleRollups::supports(category))
            .then(|| self.stale_rollups.stamp(&cache))
            .flatten();
        let cached = cache.latest_aggregate_any_hash(category).ok()??;
        if cached.get("callgraph_available").and_then(Value::as_bool) == Some(false) {
            return None;
        }
        let generated_at = cache.last_full_run(category).ok().flatten();
        let age = generated_at.map(|at| now().saturating_sub(at.max(0) as u64));
        let cached = match stamp {
            Some(stamp) if cached["status"] != "pending" => self
                .stale_rollups
                .scoped_payload(&stamp, snapshot, category, &cache, scope)
                .unwrap_or(Value::Null),
            _ => filter_outcome_for_scope_with_contributions(
                &self.data_layer_dead_code,
                None,
                JobOutcome::Fresh { payload: cached },
                snapshot,
                category,
                cache.as_ref(),
                scope,
            )
            .payload()
            .cloned()
            .unwrap_or(Value::Null),
        };
        Some((cached, generated_at, age))
    }
}

#[cfg(test)]
mod tests;
