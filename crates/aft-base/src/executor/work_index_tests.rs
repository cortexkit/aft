use std::path::{Path, PathBuf};

use super::*;

struct TestContext;

impl ExecutorApp<TestContext> for TestContext {
    fn register_memory_context(&self, _: PathBuf, _: &Arc<Self>) {}
    fn unregister_memory_context(&self, _: &Path, _: &Arc<Self>) {}
    fn actor_root_registered(&self) {}
    fn actor_root_unregistered(&self) {}
}

impl ExecutorContext for TestContext {
    type App = Self;
    type ConfigPin = ();

    fn bind_status_context(self: &Arc<Self>) {}
    fn install_callgraph_executor(&self, _: RootMaintenanceExecutor) {}
    fn app(&self) -> Arc<Self> {
        Arc::new(Self)
    }
    fn storage_dir(&self) -> PathBuf {
        unreachable!()
    }
    fn teardown_deleted_root(&self) {}
    fn subc_unbound_quiesced(&self) -> bool {
        false
    }
    fn subc_lifecycle_admission(&self) -> SubcLifecycleAdmission {
        SubcLifecycleAdmission::default()
    }
    fn run_if_subc_bound_generation<R>(&self, _: u64, run: impl FnOnce() -> R) -> Option<R> {
        Some(run())
    }
    fn configure_generation(&self) -> u64 {
        0
    }
    fn begin_configure_ack_phase(&self, _: &'static str) {}
    fn configure_ack_phase_snapshot(&self) -> String {
        String::new()
    }
    fn configure_tail_stage_snapshot(&self) -> Option<String> {
        None
    }
    fn pin_config(&self) -> Self::ConfigPin {}
}

type State = SchedulerState<TestContext>;

struct Harness {
    state: State,
    heavy: Arc<HeavySemaphore>,
    run_tx: Sender<RunJob<TestContext>>,
    run_rx: Receiver<RunJob<TestContext>>,
    event_tx: Sender<SchedulerEvent<TestContext>>,
    event_rx: Receiver<SchedulerEvent<TestContext>>,
    running: Vec<RunJob<TestContext>>,
    violations: AtomicUsize,
}

impl Harness {
    fn new(dense_dispatch: bool) -> Self {
        let config = ExecutorConfig {
            pool_size: 3,
            read_cap: 1,
            actor_cap: 2,
            heavy_permits: 1,
            drr_quantum: 2,
        }
        .effective();
        let heavy = Arc::new(HeavySemaphore::new(config.heavy_permits));
        let mut state = State::new(config);
        state.dense_dispatch = dense_dispatch;
        let (run_tx, run_rx) = crossbeam_channel::unbounded();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        Self {
            state,
            heavy,
            run_tx,
            run_rx,
            event_tx,
            event_rx,
            running: Vec::new(),
            violations: AtomicUsize::new(0),
        }
    }

    fn enqueue(
        &mut self,
        root: &ProjectRootId,
        class: JobClass,
        lane: Lane,
        id: &str,
        at: Instant,
        token: JobCancellation,
    ) {
        let (completion, _) = crossbeam_channel::bounded(1);
        self.state
            .update_actor_queue(root, |actor| {
                actor.push_job(
                    class,
                    lane,
                    QueuedJob {
                        request_id: id.into(),
                        command: id.into(),
                        job: Box::new(|_| {
                            unreachable!("admission test does not execute job bodies")
                        }),
                        completion: CompletionSender::Sync(completion),
                        queued_at: at,
                        cancellation: Some(token),
                        maintenance_coalesce_key: None,
                        rerun: None,
                        force_exclusive: false,
                        not_before: None,
                        exclusive_attempts: 0,
                        passed_since: None,
                        provider_generation: None,
                    },
                )
            })
            .expect("registered root");
    }

    fn dispatch(&mut self) {
        dispatch_runnable(
            &mut self.state,
            &self.heavy,
            &self.run_tx,
            &self.event_tx,
            &self.violations,
        );
    }

    fn collect_started(&mut self) -> Vec<String> {
        let start = self.running.len();
        self.running.extend(self.run_rx.try_iter());
        self.running[start..]
            .iter()
            .map(|job| job.request_id.clone())
            .collect()
    }

    fn finish(&mut self, index: usize, outcome: JobCompletionOutcome) {
        let mut job = self.running.remove(index);
        job.completion_guard.as_mut().unwrap().set_outcome(outcome);
        drop(job);
        let SchedulerEvent::Completed(event) = self.event_rx.try_recv().expect("completion queued")
        else {
            panic!("expected completion");
        };
        complete_job(&mut self.state, event).expect("running job recorded");
    }
}

fn roots(dir: &Path, count: usize) -> Vec<ProjectRootId> {
    (0..count)
        .map(|i| {
            let path = dir.join(format!("checkout-{i:04}"));
            std::fs::create_dir(&path).unwrap();
            ProjectRootId::from_path(&path).unwrap()
        })
        .collect()
}

fn random(seed: &mut u64, limit: usize) -> usize {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    ((*seed >> 32) as usize) % limit
}

#[test]
fn sparse_dispatch_matches_dense_selection_after_queue_and_root_changes() {
    let dir = tempfile::tempdir().unwrap();
    let roots = roots(dir.path(), 37);
    let mut sparse = Harness::new(false);
    let mut dense = Harness::new(true);
    // At equal bind timestamps the old dispatcher used the map's traversal
    // order, so compare maps with the same hash seed and registration history.
    dense.state.actors = HashMap::with_hasher(sparse.state.actors.hasher().clone());
    let mut seed = 0x594e_12fc;
    let mut tokens = Vec::new();
    let fresh = Instant::now() + Duration::from_secs(60);
    let old = Instant::now() - Duration::from_secs(60);
    for (i, root) in roots.iter().enumerate() {
        for harness in [&mut sparse, &mut dense] {
            harness
                .state
                .insert_actor(root.clone(), Arc::new(TestContext));
            if i < 2 {
                harness.enqueue(
                    root,
                    JobClass::Interactive,
                    Lane::Mutating,
                    &format!("subc-bind-tie-{i}"),
                    old,
                    JobCancellation::new(),
                );
            }
        }
    }

    for step in 0..2500 {
        let root = &roots[random(&mut seed, roots.len())];
        let present = sparse.state.actors.get(root);
        match random(&mut seed, 10) {
            0 if present.is_none() => {
                for harness in [&mut sparse, &mut dense] {
                    harness
                        .state
                        .insert_actor(root.clone(), Arc::new(TestContext));
                }
            }
            1 if present.is_some_and(ActorState::is_idle) => {
                for harness in [&mut sparse, &mut dense] {
                    harness.state.remove_registered_actor(root).unwrap();
                }
            }
            2 if present.is_some() => {
                for harness in [&mut sparse, &mut dense] {
                    harness
                        .state
                        .update_actor_queue(root, ActorState::cancel_queued_root_work);
                }
            }
            3 if !tokens.is_empty() => {
                let i = random(&mut seed, tokens.len());
                let (root, a, b) = tokens.swap_remove(i);
                let remove = |harness: &mut Harness, token: JobCancellation| {
                    token.request_cancel();
                    harness
                        .state
                        .update_actor_queue(&root, |actor| {
                            actor
                                .remove_queued_cancellable(&token)
                                .map(|job| job.request_id)
                        })
                        .flatten()
                };
                assert_eq!(remove(&mut sparse, a), remove(&mut dense, b));
            }
            4 | 5 if !sparse.running.is_empty() => {
                let i = random(&mut seed, sparse.running.len());
                let outcome = if random(&mut seed, 8) == 0 {
                    JobCompletionOutcome::Panicked
                } else {
                    JobCompletionOutcome::Completed
                };
                sparse.finish(i, outcome);
                dense.finish(i, outcome);
            }
            _ if present.is_some_and(|actor| !actor.fatal) => {
                let lane = ALL_LANES[random(&mut seed, ALL_LANES.len())];
                let class = if !matches!(
                    lane,
                    Lane::CallLedger | Lane::ProviderMetadata | Lane::UrlFetch
                ) && random(&mut seed, 2) == 0
                {
                    JobClass::Maintenance
                } else {
                    JobClass::Interactive
                };
                let id = if is_bind_job(class, lane, "subc-bind-test") && random(&mut seed, 2) == 0
                {
                    format!("subc-bind-random-{step}")
                } else {
                    format!("job-{step}")
                };
                let at = if random(&mut seed, 2) == 0 {
                    old
                } else {
                    fresh
                };
                let a = JobCancellation::new();
                let b = JobCancellation::new();
                sparse.enqueue(root, class, lane, &id, at, a.clone());
                dense.enqueue(root, class, lane, &id, at, b.clone());
                tokens.push((root.clone(), a, b));
            }
            _ => {}
        }
        sparse.dispatch();
        dense.dispatch();
        assert_eq!(
            sparse.collect_started(),
            dense.collect_started(),
            "step {step}"
        );
        assert_eq!(sparse.state.cursor, dense.state.cursor, "step {step}");
        let snapshot = sparse.state.dispatch_liveness_snapshot();
        for (class, queued) in [
            (JobClass::Interactive, snapshot.interactive.queued),
            (JobClass::Maintenance, snapshot.maintenance.queued),
        ] {
            let dense_queued = dense
                .state
                .actors
                .values()
                .map(|actor| actor.class_queues(class).queued_count())
                .sum::<usize>();
            assert_eq!(queued, dense_queued, "step {step} {class:?}");
        }
        for (root, actor) in &sparse.state.actors {
            let reference = &dense.state.actors[root];
            assert_eq!(actor.deficit, reference.deficit, "step {step} at {root:?}");
            assert_eq!(
                actor.dispatch_indexed,
                actor.deficit != 0 || actor.has_queued_jobs()
            );
        }
    }
}

#[test]
fn dispatch_root_examinations_do_not_scale_with_idle_registrations() {
    let dir = tempfile::tempdir().unwrap();
    let measure = std::env::var_os("AFT_MEASURE_IDLE_DISPATCH").is_some();
    let roots = roots(dir.path(), if measure { 2001 } else { 501 });
    let mut counts = Vec::new();
    for idle in [10, 500, 2000]
        .into_iter()
        .filter(|idle| *idle < roots.len())
    {
        for dense in [true, false] {
            let mut harness = Harness::new(dense);
            for root in &roots[..=idle] {
                harness
                    .state
                    .insert_actor(root.clone(), Arc::new(TestContext));
            }
            let iterations = if measure { 300 } else { 1 };
            let mut elapsed = Duration::ZERO;
            for _ in 0..iterations {
                harness.enqueue(
                    &roots[idle],
                    JobClass::Interactive,
                    Lane::PureRead,
                    "read",
                    Instant::now(),
                    JobCancellation::new(),
                );
                let start = Instant::now();
                harness.dispatch();
                elapsed += start.elapsed();
                assert_eq!(harness.collect_started(), ["read"]);
                harness.finish(0, JobCompletionOutcome::Completed);
            }
            let examined = harness.state.dispatch_roots_examined / iterations as usize;
            if dense {
                assert!(examined > idle);
            } else {
                counts.push(examined);
                assert!((1..=6).contains(&examined));
            }
            if measure {
                println!("dispatch: {idle} idle, dense={dense}, {:.0} ns/pass, {examined} roots examined", elapsed.as_nanos() as f64 / f64::from(iterations));
            }
        }
    }
    assert!(counts.windows(2).all(|pair| pair[0] == pair[1]));
}
