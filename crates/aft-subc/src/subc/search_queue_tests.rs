use super::*;
use aft_base::executor::{
    complete_job, dispatch_runnable, ActorState, CompletionSender, ExecutorConfig, HeavySemaphore,
    JobClass, JobCompletionOutcome, QueuedJob, RunJob, SchedulerEvent, SchedulerState,
};
use std::sync::atomic::AtomicUsize;

fn queue(actor: &mut ActorState<AppContext>, lane: Lane, id: String, queued_at: Instant) {
    let (tx, _) = crossbeam_channel::bounded(1);
    actor.push_job(
        JobClass::Interactive,
        lane,
        QueuedJob {
            job: Box::new(|_| panic!("this test drives admission, not execution")),
            completion: CompletionSender::Sync(tx),
            request_id: id,
            command: "search".into(),
            queued_at,
            cancellation: None,
            maintenance_coalesce_key: None,
            rerun: None,
            force_exclusive: false,
            not_before: None,
            exclusive_attempts: 0,
            passed_since: None,
            provider_generation: None,
        },
    );
}

fn complete(
    state: &mut SchedulerState<AppContext>,
    mut job: RunJob<AppContext>,
    events: &crossbeam_channel::Receiver<SchedulerEvent<AppContext>>,
) {
    job.completion_guard
        .as_mut()
        .unwrap()
        .set_outcome(JobCompletionOutcome::Completed);
    drop(job);
    let SchedulerEvent::Completed(event) = events.try_recv().expect("job reported completion")
    else {
        panic!("expected a completion event");
    };
    assert_eq!(complete_job(state, event), Some(JobClass::Interactive));
}

fn warm_context(root: &ProjectRootId) -> Arc<AppContext> {
    std::fs::write(root.as_path().join("source.txt"), "warm search fixture\n").unwrap();
    let git = |args: &[&str]| {
        let output = crate::git_test_support::git_command()
            .current_dir(root.as_path())
            .args([
                "-c",
                "user.name=AFT",
                "-c",
                "user.email=aft@example.test",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "--all"]);
    git(&["commit", "-qm", "search fixture"]);
    let ctx = test_support::test_ctx();
    ctx.set_canonical_cache_root(root.as_path().to_path_buf());
    ctx.update_config(|config| {
        config.project_root = Some(root.as_path().to_path_buf());
        config.indexes.trigram = true;
        config.indexes.semantic = false;
        config.indexes.callgraph = false;
    });
    aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
    ctx
}

#[test]
fn warm_search_burst_does_not_wait_for_cold_root_heavy_permits() {
    const HEAVY_PERMITS: usize = 3;
    const WARM_ROOTS: usize = 3;
    const CALLS_PER_ROOT: usize = 4;
    const COLD_DURATION_MS: u64 = 23_700;

    let config = ExecutorConfig {
        pool_size: 4,
        actor_cap: 3,
        heavy_permits: HEAVY_PERMITS,
        ..Default::default()
    }
    .effective();
    let heavy = Arc::new(HeavySemaphore::new(config.heavy_permits));
    let mut state = SchedulerState::new(config);
    let (runs, admitted) = crossbeam_channel::unbounded();
    let (events, completions) = crossbeam_channel::unbounded();
    let violations = AtomicUsize::new(0);
    let dispatch = |state: &mut SchedulerState<AppContext>| {
        dispatch_runnable(state, &heavy, &runs, &events, &violations);
    };

    let args = json!({"query": "where is the warm search fixture"});
    let enqueued_at = Instant::now();
    let (_cold_dir, cold_root) = test_support::test_root("cold-search-root");
    let cold_ctx = test_support::test_ctx();
    cold_ctx.set_canonical_cache_root(cold_root.as_path().to_path_buf());
    cold_ctx.update_config(|config| {
        config.project_root = Some(cold_root.as_path().to_path_buf());
        config.indexes.trigram = true;
    });
    let mut cold_actor = ActorState::new(cold_ctx.clone());
    for call in 0..HEAVY_PERMITS {
        let lane = lane_for("search", &args, || Some(cold_ctx.clone()));
        assert_eq!(lane, Lane::HeavyInit);
        queue(&mut cold_actor, lane, format!("cold-{call}"), enqueued_at);
    }
    assert!(matches!(
        cold_ctx.probe_data_checkout(),
        Some(crate::data_layer::surfaces::DataCheckoutProbe::NotBound)
    ));
    state.actor_order.push(cold_root.clone());
    state.actors.insert(cold_root, cold_actor);
    dispatch(&mut state);
    let cold_jobs: Vec<_> = admitted.try_iter().collect();
    assert_eq!(cold_jobs.len(), HEAVY_PERMITS);
    assert!(cold_jobs
        .iter()
        .all(|job| job.request_id.starts_with("cold-")));

    let mut warm_dirs = Vec::new();
    for index in 0..WARM_ROOTS {
        let (dir, root) = test_support::test_root("warm-search-root");
        let ctx = warm_context(&root);
        let mut actor = ActorState::new(ctx.clone());
        for call in 0..CALLS_PER_ROOT {
            let lane = lane_for("search", &args, || Some(ctx.clone()));
            queue(
                &mut actor,
                lane,
                format!("warm-{index}-{call}"),
                enqueued_at,
            );
        }
        state.actor_order.push(root.clone());
        state.actors.insert(root, actor);
        warm_dirs.push(dir);
    }

    // Drain every runnable warm call at logical time zero. Only then advance
    // the clock and let the cold calls return their permits. No sleeps or CPU
    // load are needed to distinguish a lane wait from immediate admission.
    let mut waits_ms = Vec::new();
    let mut drain = |state: &mut SchedulerState<AppContext>, elapsed_ms| loop {
        dispatch(state);
        let jobs: Vec<_> = admitted.try_iter().collect();
        if jobs.is_empty() {
            break;
        }
        for job in jobs {
            assert!(job.request_id.starts_with("warm-"));
            waits_ms.push(elapsed_ms);
            complete(state, job, &completions);
        }
    };
    drain(&mut state, 0);
    for cold in cold_jobs {
        complete(&mut state, cold, &completions);
    }
    drain(&mut state, COLD_DURATION_MS);

    assert_eq!(waits_ms.len(), WARM_ROOTS * CALLS_PER_ROOT);
    let worst_ms = waits_ms.into_iter().max().unwrap();
    println!("warm searches: {WARM_ROOTS} roots × {CALLS_PER_ROOT} calls, worst queue wait {worst_ms} ms");
    assert_eq!(worst_ms, 0, "warm searches queued behind a cold root");
}

#[test]
fn warm_search_lane_requires_resident_local_views() {
    use aft_engine::data_layer::meaning_query::DataSemantic;
    use aft_engine::test_bridge::display_data::meaning::fill_with_constant_vectors_for_test;

    let (_dir, root) = test_support::test_root("warm-meaning-search");
    std::fs::write(
        root.as_path().join("source.rs"),
        "pub fn warm_search_fixture() -> u32 { 42 }\n",
    )
    .unwrap();
    let ctx = warm_context(&root);
    let args = json!({"query": "where is the warm search fixture"});
    let choose = |arguments: &Value| lane_for("search", arguments, || Some(ctx.clone()));
    ctx.update_config(|config| config.indexes.semantic = true);
    assert_eq!(choose(&args), Lane::HeavyInit, "meaning is not open");
    assert!(
        !ctx.data_checkout().unwrap().filling(),
        "admission must not start a fill"
    );

    let _fill = fill_with_constant_vectors_for_test(root.as_path(), 2);
    crate::semantic_admission::note_opened("warm-search-test", root.as_path());
    let deadline = Instant::now() + Duration::from_secs(30);
    while !DataSemantic::current(ctx.as_ref())
        .and_then(|data| data.serving().cloned())
        .is_some_and(|meaning| meaning.complete() && meaning.coverage().chunks_embedded > 0)
    {
        assert!(
            Instant::now() < deadline,
            "fixture meaning view did not fill"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Complete coverage does not guarantee that admission can read the cached
    // members without blocking. Hold the lock to reproduce that gap.
    ctx.data_checkout()
        .unwrap()
        .meaning_plane_for_test()
        .with_members_lock_for_test(|| {
            assert_eq!(choose(&args), Lane::HeavyInit, "meaning view is contended");
        });

    // Keep the successful probe: a second probe could lose to a concurrent
    // index update even after the first one found the views ready.
    let deadline = Instant::now() + Duration::from_secs(30);
    let local_lane = loop {
        let lane = choose(&args);
        if lane == Lane::WarmSearch || Instant::now() >= deadline {
            break lane;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let scoped_lane = choose(&json!({"query": args["query"], "path": "../other"}));
    crate::semantic_admission::note_closed("warm-search-test", root.as_path());
    assert_eq!(
        local_lane,
        Lane::WarmSearch,
        "resident local views did not become ready for admission"
    );
    assert_eq!(
        scoped_lane,
        Lane::HeavyInit,
        "a scoped search may open a different checkout"
    );
}

#[test]
fn warm_search_dispatch_runs_without_the_actor_epoch_gate() {
    let (_dir, root) = test_support::test_root("warm-search-epoch");
    let ctx = warm_context(&root);
    let executor = Executor::new();
    assert!(executor.register_actor(root.clone(), ctx));
    let lane = lane(&executor, &root, "search", &json!({"query": "fixture"}));
    assert_eq!(lane, Lane::WarmSearch);
    let epoch = executor.inner.state.lock().actors[&root].epoch.clone();
    let writer = epoch.write();
    let result = executor.submit(
        root,
        lane,
        "warm-search-while-epoch-held".into(),
        Box::new(|_| Response::success("warm-search-while-epoch-held", json!({}))),
    );
    let response = result.recv_timeout(Duration::from_secs(30));
    drop(writer);
    assert!(
        response
            .expect("search must not wait for the epoch")
            .success
    );
}
