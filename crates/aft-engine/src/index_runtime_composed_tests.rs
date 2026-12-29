#[test]
fn worker_only_edits_with_tier2_enabled_do_not_refresh_the_callgraph() {
    use crate::inspect::tier2_scheduler::{
        TIER2_REFRESH_COLD_CACHE_DELAY, TIER2_REFRESH_DEBOUNCE, TIER2_REFRESH_MIN_INTERVAL,
    };
    use crate::inspect::Tier2TriggerReason;

    let quiet = Duration::from_millis(100);
    let fixture = PublicationFixture::new(quiet, quiet);
    let ctx = fixture.context();
    ctx.set_worker_only_routes(true);
    assert!(ctx.config().inspect.enabled);
    let configured_at = Instant::now()
        .checked_sub(TIER2_REFRESH_COLD_CACHE_DELAY + Duration::from_secs(1))
        .unwrap();
    ctx.reset_tier2_refresh_scheduler_at(configured_at);
    let now = Instant::now();
    assert_eq!(
        ctx.tick_tier2_refresh_scheduler_at(now, 0),
        Some(Tier2TriggerReason::ConfigureWarm)
    );
    wait_until(|| {
        crate::runtime_drain::drain_inspect_events(&ctx);
        ctx.status_bar_count_values().todos == Some(0)
    });
    let before = fixture.refreshes();
    let path = fixture.root().join("src/lib.rs");
    std::fs::write(
        &path,
        "// TODO: keep the count current\npub fn original() {}\n",
    )
    .unwrap();
    fixture.note_paths(std::slice::from_ref(&path));
    ctx.add_pending_tier2_paths([path]);
    let edited_at = now + TIER2_REFRESH_MIN_INTERVAL;
    assert_eq!(ctx.tick_tier2_refresh_scheduler_at(edited_at, 1), None);
    assert_eq!(
        ctx.tick_tier2_refresh_scheduler_at(edited_at + TIER2_REFRESH_DEBOUNCE, 0),
        Some(Tier2TriggerReason::Debounce)
    );
    wait_until(|| {
        crate::runtime_drain::drain_inspect_events(&ctx);
        ctx.status_bar_count_values().todos == Some(1)
    });
    std::thread::sleep(quiet * 3);
    assert_eq!(fixture.refreshes(), before);
    assert!(fixture.pending());
}
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aft_index::data_layer::runtime::{
    composed_checks as checks, publication_fixture::PublicationFixture as IndexFixture,
};

use crate::config::Config;
use crate::context::{AppContext, Executor};
use crate::executor::{Lane, RootMaintenanceExecutor};
use crate::index_publication_fixture::{compose_context, PublicationFixture};
use crate::path_identity::ProjectRootId;

fn context() -> AppContext {
    AppContext::new(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config::default(),
    )
}

#[test]
fn memory_live_change_applies_to_next_cold_build_admission() {
    let ctx = context();
    checks::memory_live_change_applies_to_next_cold_build_admission(
        &|config| {
            ctx.set_config(config);
        },
        &|published, candidate| {
            let live = crate::config_live::apply_live_config(published, candidate, published);
            assert_eq!(live.applied, vec!["memory"]);
            assert!(live.deferred.is_empty());
            live.next
        },
        &crate::memory::profile::publish,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn binding_many_roots_shares_waiting_threads_and_eviction_removes_deadlines() {
    checks::binding_many_roots_shares_waiting_threads_and_eviction_removes_deadlines(&|| {
        let manager = Arc::new(crate::inspect::InspectManager::new());
        manager.note_dead_code_request(Instant::now());
        Arc::new(move || manager.dead_code_timer_registration_for_test())
    });
}

impl checks::PublicationRouting for AppContext {
    fn set_worker_only_routes(&self, worker_only: bool) {
        self.set_worker_only_routes(worker_only);
    }

    fn set_standing_artifact_exempt(&self, exempt: bool) {
        self.set_standing_artifact_exempt(exempt);
    }
}

fn routing_context(fixture: &IndexFixture) -> Box<dyn checks::PublicationRouting> {
    Box::new(compose_context(fixture, AppContext::new))
}

#[test]
fn a_head_joining_worker_only_routes_arms_pending_changes_and_leaving_cancels_them() {
    checks::a_head_joining_worker_only_routes_arms_pending_changes_and_leaving_cancels_them(
        &routing_context,
    );
}

#[test]
fn an_admitted_refresh_finishes_after_routes_become_worker_only_without_rearming_quiet() {
    checks::an_admitted_refresh_finishes_after_routes_become_worker_only_without_rearming_quiet(
        &routing_context,
    );
}

#[test]
fn standing_roots_keep_quiet_refresh_with_worker_only_routes() {
    checks::standing_roots_keep_quiet_refresh_with_worker_only_routes(&routing_context);
}

#[test]
fn worker_only_publication_thresholds_do_not_schedule_follow_up_refreshes() {
    checks::worker_only_publication_thresholds_do_not_schedule_follow_up_refreshes(
        &routing_context,
    );
}

/// A bound root whose checkout holds resolved files that no refresh can use:
/// an edit waits, and the engine that resolved them is gone.
fn superseded_overlay() -> (IndexFixture, Arc<AppContext>) {
    let long = Duration::from_secs(600);
    let fixture = IndexFixture::new(long, long);
    let ctx = Arc::new(compose_context(&fixture, AppContext::new));
    ctx.mark_subc_bound();
    let handle = fixture.checkout_handle();
    let edit = |name: &str| {
        let path = fixture.root().join(format!("src/{name}.rs"));
        std::fs::write(&path, format!("pub fn {name}() {{}}\n")).unwrap();
        fixture.note_paths(&[path]);
    };
    edit("resolved");
    assert!(matches!(
        handle.fresh_view(Duration::from_secs(60)),
        aft_index::data_layer::runtime::Fresh::Ready(_)
    ));
    fixture.wait_for_work();
    ctx.set_worker_only_routes(true);
    edit("waiting");
    let checkout = handle.checkout();
    assert!(checkout.refreshed_files() > 0 && fixture.pending());
    checkout.drop_engine_for_test();
    (fixture, ctx)
}

/// Readers of a bound root would see resolved edits as pending again, so only
/// an unbound root lets go of an overlay no refresh can use.
#[test]
fn only_an_unbound_root_releases_a_superseded_overlay() {
    let (fixture, ctx) = superseded_overlay();
    let handle = fixture.checkout_handle();
    let checkout = handle.checkout();

    assert!(!ctx.release_superseded_overlay_in_background());
    assert!(checkout.refreshed_files() > 0);
    ctx.mark_subc_unbound();
    assert!(ctx.release_superseded_overlay_in_background());
    wait_until(|| checkout.refreshed_files() == 0);
    assert!(fixture.pending());
    assert!(!ctx.release_superseded_overlay_in_background());
}

#[test]
fn a_rebind_cannot_finish_while_a_superseded_overlay_is_taken() {
    let (fixture, ctx) = superseded_overlay();
    let handle = fixture.checkout_handle();
    let checkout = handle.checkout();
    ctx.mark_subc_unbound();

    // A rebind between the check and the change finishes there unless the
    // lifecycle lock holds it back.
    let taken = ctx.take_superseded_overlay(|| {
        if ctx.try_subc_unbound_quiesced().is_some() {
            ctx.mark_subc_bound();
        }
    });
    assert!(
        ctx.subc_unbound_quiesced(),
        "a rebind finished before the overlay was taken"
    );
    assert!(taken.is_some());
    assert_eq!(checkout.refreshed_files(), 0);
    // The overlay is still to be freed here, and a rebind does not wait.
    assert_eq!(ctx.try_subc_unbound_quiesced(), Some(true));
    ctx.mark_subc_bound();
    drop(taken);
}

#[test]
fn a_root_rebound_before_the_release_keeps_its_overlay() {
    let (fixture, ctx) = superseded_overlay();
    let handle = fixture.checkout_handle();
    ctx.mark_subc_unbound();
    ctx.mark_subc_bound();
    assert!(ctx
        .take_superseded_overlay(|| panic!("a bound root was admitted"))
        .is_none());
    assert!(handle.checkout().refreshed_files() > 0);
}

#[test]
fn worker_only_rescans_leave_the_call_graph_to_its_next_use() {
    checks::worker_only_rescans_leave_the_call_graph_to_its_next_use(&routing_context);
}

fn actor(
    root: &Path,
) -> (
    Arc<AppContext>,
    Executor,
    ProjectRootId,
    RootMaintenanceExecutor,
) {
    let ctx = Arc::new(context());
    ctx.mark_subc_bound();
    let executor = Executor::new();
    let root_id = ProjectRootId::from_path(root).unwrap();
    assert!(executor.register_actor(root_id.clone(), Arc::clone(&ctx)));
    let maintenance = ctx
        .callgraph_executor_for_test()
        .expect("registering the actor installs its executor");
    (ctx, executor, root_id, maintenance)
}

#[test]
fn admitted_work_runs_off_the_executor_and_blocks_no_other_work() {
    checks::admitted_work_runs_off_the_executor_and_blocks_no_other_work(|root| {
        let (_ctx, executor, root_id, maintenance) = actor(root);
        let read = move || {
            executor.submit(
                root_id.clone(),
                Lane::PureRead,
                "read".to_string(),
                Box::new(|_| crate::protocol::Response::success("read", serde_json::Value::Null)),
            )
        };
        (maintenance, Box::new(read))
    });
}

fn bindable_actor(root: &Path) -> (RootMaintenanceExecutor, Box<dyn Fn(bool)>) {
    let (ctx, executor, _, maintenance) = actor(root);
    let set_bound = move |bound| {
        let _keep_actor_alive = &executor;
        if bound {
            ctx.mark_subc_bound();
        } else {
            ctx.mark_subc_unbound();
        }
    };
    (maintenance, Box::new(set_bound))
}

#[test]
fn an_unbound_root_builds_nothing_until_it_is_bound() {
    checks::an_unbound_root_builds_nothing_until_it_is_bound(bindable_actor);
}

#[test]
fn a_refresh_of_a_root_closed_in_the_queue_does_not_run() {
    checks::a_refresh_of_a_root_closed_in_the_queue_does_not_run(bindable_actor);
}

#[test]
fn a_watcher_start_compares_an_open_root_once() {
    checks::a_watcher_start_compares_an_open_root_once(bindable_actor);
}

fn wait_until(ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < deadline, "background work did not finish");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn eviction_context(root: &std::path::Path) -> impl FnOnce() -> bool {
    let ctx = crate::context::AppContext::new(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config::default(),
    );
    ctx.set_canonical_cache_root(root.to_path_buf());
    // An eviction gives up instead of waiting for a lock, and the reaper tries
    // again later. Another test can hold the tables that all roots share.
    move || {
        (0..500).any(|_| {
            ctx.try_evict_idle_artifacts() || {
                std::thread::sleep(std::time::Duration::from_millis(10));
                false
            }
        })
    }
}

#[test]
fn root_eviction_retires_query_embed_health_and_backend_probes() {
    aft_index::semantic_index::eviction_test_driver::root_eviction_retires_query_embed_health_and_backend_probes(
        eviction_context,
    );
}

#[test]
fn root_eviction_forgets_synapse_page_limits_and_lane_pauses() {
    aft_index::synapse_embed::root_eviction_forgets_synapse_page_limits_and_lane_pauses(
        eviction_context,
    );
}

#[test]
fn polling_a_running_fill_does_not_reload_the_model_when_the_followup_is_empty() {
    use crate::config::{SemanticBackend, SemanticBackendConfig};
    use crate::context::AppContext;
    use crate::context::SemanticIndexStatus;
    use crate::data_layer::meaning_query::DATA_LAYER_BUILD_STAGE;
    use crate::data_layer::{
        meaning,
        meaning_query::{test_support, DataSemantic},
    };
    let dir = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn widget_count() -> u32 { 7 }\n",
    )
    .unwrap();
    let (base_url, gate) = test_support::serve("never-held");
    gate.open();
    let config = crate::config::Config {
        project_root: Some(root.clone()),
        storage_dir: Some(storage.path().to_path_buf()),
        indexes: crate::config::IndexesConfig {
            trigram: true,
            semantic: true,
            callgraph: false,
        },
        semantic: SemanticBackendConfig {
            backend: SemanticBackend::OpenAiCompatible,
            model: "test-hashed".to_string(),
            base_url: Some(base_url),
            ..SemanticBackendConfig::default()
        },
        ..crate::config::Config::default()
    };
    let ctx = AppContext::new(Box::new(crate::parser::TreeSitterProvider::new()), config);
    ctx.set_canonical_cache_root(root.clone());
    crate::semantic_admission::note_opened("data-layer-meaning-empty-followup", &root);
    let held_build = crate::data_layer::runtime::hold_builds_for_test(&root);
    let held_load = meaning::hold_model_loads_for_test(&root);

    // Configure meaning before the text build publishes and starts the first fill.
    assert!(matches!(
        DataSemantic::current(&ctx).unwrap().status(),
        SemanticIndexStatus::Building { stage, .. } if stage == DATA_LAYER_BUILD_STAGE
    ));
    drop(held_build);
    held_load.wait_for_load();

    // Polling during the held round requests a follow-up, even though the
    // only file will already be embedded when that round starts.
    assert!(matches!(
        DataSemantic::current(&ctx).unwrap().status(),
        SemanticIndexStatus::Building { stage, .. } if stage == meaning::STARTING_STAGE
    ));
    held_load.release();
    let loads = held_load.loads_after_done_rounds(2);
    let data = DataSemantic::probe(&ctx).unwrap();
    let plane = data.serving().unwrap();
    assert!(plane.complete());
    assert_eq!(plane.coverage().files_embedded, 1);
    assert_eq!(loads, 1, "the empty follow-up must not load the model");
    eprintln!("model loads after two completed rounds: {loads}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn matcher_fixture(
    root: &std::path::Path,
) -> (
    aft_index::watcher_backend::activity_tests::MatcherFixture,
    impl FnOnce(),
) {
    let ctx = crate::context::AppContext::new(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.into()),
            ..Default::default()
        },
    );
    let fixture = (
        ctx.shared_gitignore(),
        ctx.gitignore_generation(),
        ctx.index_watcher_counters(),
    );
    (fixture, move || ctx.clear_gitignore())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn idle_backend_observes_matcher_publication_without_file_events() {
    aft_index::watcher_backend::activity_tests::idle_backend_observes_matcher_publication_without_file_events(matcher_fixture);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn backend_reads_initial_generation_after_registering_matcher_wake() {
    aft_index::watcher_backend::activity_tests::backend_reads_initial_generation_after_registering_matcher_wake(matcher_fixture);
}
