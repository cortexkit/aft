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
        let output = std::process::Command::new("git")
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
    let mut cold_actor = ActorState::new(cold_ctx.clone());
    for call in 0..HEAVY_PERMITS {
        let lane = lane("search", &args, || Some(cold_ctx.clone()));
        queue(&mut cold_actor, lane, format!("cold-{call}"), enqueued_at);
    }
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
            let lane = lane("search", &args, || Some(ctx.clone()));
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
