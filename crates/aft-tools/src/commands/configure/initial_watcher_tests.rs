use super::*;
use crate::data_layer::host::{IndexHost, TextView};

fn standalone(root: &Path, storage: &Path) -> AppContext {
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config {
            project_root: Some(root.to_path_buf()),
            storage_dir: Some(storage.to_path_buf()),
            ..Config::default()
        },
    );
    ctx.set_canonical_cache_root(root.to_path_buf());
    let checkout = ctx.data_checkout().unwrap();
    checkout.wait_for_memory_profile_idle_for_test();
    assert!(checkout.view().is_some());
    assert!(!ctx.watcher_runtime_active());
    crate::runtime_drain::standalone_root_configured(&ctx);
    ctx
}

/// The watch attaches after the session walked its folder, and again after
/// a restart. A repository added before either one has no event of its own.
#[test]
fn attaching_a_parent_folders_watcher_looks_for_repositories_added_before() {
    use crate::parent_search as parent;
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    fs::create_dir_all(root.join("first/.git")).unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config {
            project_root: Some(root.clone()),
            storage_dir: Some(storage.path().to_path_buf()),
            ..Config::default()
        },
    );
    ctx.set_canonical_cache_root(root.clone());
    let planes = parent::RequestedPlanes {
        trigram: true,
        semantic: false,
        callgraph: false,
    };
    assert!(parent::prepare_with_budget(
        &root,
        planes,
        Duration::from_secs(30)
    ));
    assert!(parent::activate(
        &ctx,
        &root,
        storage.path(),
        &ctx.config().semantic
    ));
    let session = parent::session_for_root(&root).unwrap();
    assert!(session.wait_rounds(1, Duration::from_secs(30)));
    let wait_for = |what: &str, done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "{what} never happened");
            thread::sleep(Duration::from_millis(5));
        }
    };

    for (added, children) in [("second", 2), ("third", 3)] {
        // Held here, a walk cannot find the new repository first, and
        // what the attachment told the session stays visible.
        let hold = parent::hold_discovery_for_test(&root);
        fs::create_dir_all(root.join(added).join(".git")).unwrap();
        assert!(session.coverage().unchecked.is_empty(), "before {added}");
        let result =
            configure_project_watcher(&ctx, ctx.configure_generation(), |startup, wait| {
                prepare_project_watcher_runtime(
                    &ctx,
                    startup,
                    &root,
                    Vec::new(),
                    |_, _, tx| Ok::<_, &'static str>(tx),
                    |builder, job| builder.spawn(job),
                    wait,
                )
            });
        assert_eq!(result, Some(true));
        wait_for("the attachment's request to look again", &|| {
            session.coverage().unchecked == [root.clone()]
        });
        drop(hold);
        wait_for("the added repository", &|| {
            session.children().len() == children
        });
        wait_for("the end of the gap", &|| {
            session.coverage().unchecked.is_empty()
        });
    }
    ctx.stop_watcher_runtime();
    parent::deactivate(&root);
}

#[test]
fn initial_standalone_watcher_spawn_refusal_leaves_text_ready() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    fs::write(root.join("kept.ts"), "export const marker = true;\n").unwrap();
    let ctx = standalone(&root, storage.path());
    let result = configure_project_watcher(
        &ctx,
        ctx.configure_generation(),
        |startup, await_backend| {
            prepare_project_watcher_runtime(
                &ctx,
                startup,
                &root,
                Vec::new(),
                |_, _, tx| Ok::<_, &'static str>(tx),
                |_, _| Err(std::io::Error::other("thread spawn refused")),
                await_backend,
            )
        },
    );
    assert_eq!(result, Some(false));
    assert!(!ctx.watcher_runtime_active());
    assert!(matches!(IndexHost::text_view(&ctx), TextView::Ready(_)));
    assert_unwatched_index_answer(&ctx);
}

#[test]
fn initial_standalone_watcher_native_attach_failure_leaves_text_ready() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    fs::write(root.join("kept.ts"), "export const marker = true;\n").unwrap();
    let ctx = standalone(&root, storage.path());
    let result = configure_project_watcher(
        &ctx,
        ctx.configure_generation(),
        |startup, await_backend| {
            prepare_project_watcher_runtime(
                &ctx,
                startup,
                &root,
                Vec::new(),
                |_, _, _| Err::<(), _>("native attach refused"),
                |builder, job| builder.spawn(job),
                await_backend,
            )
        },
    );
    assert_eq!(result, Some(true));
    let deadline = Instant::now() + Duration::from_secs(15);
    while !ctx
        .degraded_reasons()
        .iter()
        .any(|reason| reason == "watcher_unavailable")
    {
        crate::runtime_drain::drain_watcher_events(&ctx);
        assert!(
            Instant::now() < deadline,
            "native attach failure was not drained"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!ctx.watcher_runtime_active());
    assert!(matches!(IndexHost::text_view(&ctx), TextView::Ready(_)));
    assert_unwatched_index_answer(&ctx);
}

fn assert_unwatched_index_answer(ctx: &AppContext) {
    use crate::response_finalize::{attach_watcher_gap, query_pending};
    use serde_json::json;

    for command in ["search", "grep", "call_tree"] {
        let (gap, _) = query_pending(ctx, command);
        let mut response =
            Response::success("unwatched", json!({"text": "No matches", "complete": true}));
        attach_watcher_gap(&mut response, gap);
        assert_eq!(response.data["complete"], false, "{command}: {response:?}");
        assert_eq!(response.data["gaps"][0]["kind"], "watcher_unavailable");
        assert!(response.data["text"].as_str().unwrap().ends_with(
            "AFT can't watch this folder right now, so changes made outside AFT may be missing here."
        ));
    }
    assert!(query_pending(ctx, "read").0.is_none());
}

fn unwatched_comparison_fixture() -> (tempfile::TempDir, tempfile::TempDir, AppContext) {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    fs::write(
        root.join("kept.ts"),
        "export const originalMarker = true;\n",
    )
    .unwrap();
    fs::write(root.join("another.ts"), "export const another = true;\n").unwrap();
    let ctx = standalone(&root, storage.path());
    let checkout = ctx.data_checkout().unwrap();
    checkout.set_unwatched_comparison_end_for_test(Instant::now() - Duration::from_secs(181));
    (project, storage, ctx)
}

fn refuse_unwatched_comparison_fixture_watcher(ctx: &AppContext) {
    ctx.expect_project_watcher(ctx.configure_generation(), ctx.watcher_gap_epoch())
        .unwrap()
        .failed();
}

fn unwatched_comparison_grep(ctx: &AppContext) -> Response {
    use crate::response_finalize::{finish_watcher_query, query_pending};
    let req = serde_json::from_value(serde_json::json!({
        "id": "unwatched-grep", "command": "grep", "pattern": "newOutsideMarker",
    }))
    .unwrap();
    let generation = ctx.configure_generation();
    let (gap, _) = query_pending(ctx, "grep");
    let mut response = crate::commands::grep::handle_grep(&req, ctx);
    assert!(response.success, "{response:?}");
    assert!(!response.notices.read_from_disk, "{response:?}");
    finish_watcher_query(ctx, generation, &mut response, gap);
    response
}

fn wait_for_unwatched_comparison(checkout: &crate::data_layer::runtime::DataCheckout) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while checkout.unwatched_comparison_in_flight_for_test() {
        assert!(
            Instant::now() < deadline,
            "unwatched comparison did not finish"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn unwatched_comparison_answers_from_the_current_index_then_finds_the_change() {
    use aft_index::data_layer::checkout::source_work_for_test;

    let (_project, _storage, ctx) = unwatched_comparison_fixture();
    refuse_unwatched_comparison_fixture_watcher(&ctx);
    let checkout = ctx.data_checkout().unwrap();
    let root = checkout.root();
    let count = source_work_for_test(root).comparisons;
    fs::write(
        root.join("new.ts"),
        "export const newOutsideMarker = true;\n",
    )
    .unwrap();

    let (walk, release) = checkout.hold_unwatched_walk_for_test();
    let first = unwatched_comparison_grep(&ctx);
    assert_eq!(first.data["total_matches"], 0, "{first:?}");
    assert_eq!(first.data["gaps"][0]["kind"], "watcher_unavailable");
    assert!(first.data["text"]
        .as_str()
        .unwrap()
        .contains(crate::response_finalize::WATCHER_UNAVAILABLE_NOTICE));
    walk.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(unwatched_comparison_grep(&ctx).data["total_matches"], 0);
    release.send(()).unwrap();
    wait_for_unwatched_comparison(&checkout);

    let next = unwatched_comparison_grep(&ctx);
    assert_eq!(next.data["total_matches"], 1, "{next:?}");
    assert_eq!(next.data["gaps"][0]["kind"], "watcher_unavailable");
    assert!(!checkout.unwatched_comparison_in_flight_for_test());
    assert_eq!(source_work_for_test(root).comparisons, count + 1);
}

#[test]
fn unwatched_comparison_close_cancels_the_walk_without_recording_a_partial_result() {
    use aft_index::data_layer::checkout::source_work_for_test;

    let (_project, _storage, ctx) = unwatched_comparison_fixture();
    refuse_unwatched_comparison_fixture_watcher(&ctx);
    let checkout = ctx.data_checkout().unwrap();
    let root = checkout.root();
    let count = source_work_for_test(root).comparisons;
    fs::remove_file(root.join("kept.ts")).unwrap();
    fs::write(
        root.join("new.ts"),
        "export const newOutsideMarker = true;\n",
    )
    .unwrap();

    let (walk, release) = checkout.hold_unwatched_walk_for_test();
    assert_eq!(unwatched_comparison_grep(&ctx).data["total_matches"], 0);
    walk.recv_timeout(Duration::from_secs(30)).unwrap();
    ctx.mark_subc_unbound();
    release.send(()).unwrap();
    wait_for_unwatched_comparison(&checkout);
    assert_eq!(source_work_for_test(root).comparisons, count + 1);
    let view = checkout.view().unwrap();
    assert!(view.current_state().get(b"kept.ts").is_some());
    assert!(view.current_state().get(b"new.ts").is_none());
}

#[test]
fn unwatched_comparison_leaves_unrequested_working_and_closed_watchers_alone() {
    let (_project, _storage, ctx) = unwatched_comparison_fixture();
    let checkout = ctx.data_checkout().unwrap();
    let ask = || {
        assert!(unwatched_comparison_grep(&ctx).data["gaps"].is_null());
        assert!(!checkout.unwatched_comparison_in_flight_for_test());
    };
    ask();

    let (_send, receive) = watcher_filter::watcher_dispatch_channel();
    let (release, stay_alive) = mpsc::channel::<()>();
    let thread = thread::spawn(move || {
        let _ = stay_alive.recv();
    });
    ctx.install_watcher_runtime(
        receive,
        WatcherThreadHandle::new(Arc::new(AtomicBool::new(false)), thread),
    );
    assert!(ctx.watcher_runtime_active());
    ask();
    drop(release);
    ctx.stop_watcher_runtime();

    refuse_unwatched_comparison_fixture_watcher(&ctx);
    ctx.mark_subc_unbound();
    ask();
}

#[test]
fn initial_standalone_watcher_reconciles_delete_before_attach() {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let deleted = root.join("deleted.ts");
    fs::write(&deleted, "export const deletionMarker = true;\n").unwrap();
    let ctx = standalone(&root, storage.path());
    let checkout = ctx.data_checkout().unwrap();
    let contains_deleted = || {
        checkout
            .view()
            .unwrap()
            .current_state()
            .get(b"deleted.ts")
            .is_some()
    };
    assert!(contains_deleted());
    let (entered, attaching) = mpsc::channel();
    let (release, arm) = mpsc::channel();
    let result = configure_project_watcher(
        &ctx,
        ctx.configure_generation(),
        |startup, await_backend| {
            prepare_project_watcher_runtime(
                &ctx,
                startup,
                &root,
                Vec::new(),
                move |_, _, tx| {
                    entered.send(()).unwrap();
                    arm.recv().map_err(|_| "attachment cancelled")?;
                    Ok::<_, &'static str>(tx)
                },
                |builder, job| builder.spawn(job),
                await_backend,
            )
        },
    );
    assert_eq!(result, Some(true));
    attaching.recv_timeout(Duration::from_secs(30)).unwrap();
    // Attachment is held through configure and a maintenance pass. A
    // synchronous startup would time out waiting for the release below.
    // The text view already saw this file, but the delete emits no event.
    fs::remove_file(&deleted).unwrap();
    crate::runtime_drain::drain_watcher_events(&ctx);
    assert!(matches!(IndexHost::text_view(&ctx), TextView::Ready(_)));
    assert!(
        contains_deleted(),
        "the attachment reconcile must not start before the watcher arms"
    );
    release.send(()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    while contains_deleted() {
        crate::runtime_drain::drain_watcher_events(&ctx);
        assert!(
            Instant::now() < deadline,
            "delete before native attach stayed in the text view"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

/// The daemon's configure tail starts the watcher on a thread of its own,
/// so the checkout is often scanned before the watcher attaches. No event
/// tells of a caller added between the two.
#[test]
fn a_daemon_finds_a_caller_added_between_its_scan_and_the_watchers_attachment() {
    use crate::data_layer::runtime::Fresh;
    // Other tests count the watchers this process starts.
    let _watchers = super::tests::watcher_test_mutex()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    fs::write(root.join("sink.ts"), "export function sink() {}\n").unwrap();
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config {
            project_root: Some(root.clone()),
            storage_dir: Some(storage.path().to_path_buf()),
            ..Config::default()
        },
    ));
    ctx.set_canonical_cache_root(root.clone());
    let executor = crate::context::Executor::new();
    let root_id = crate::path_identity::ProjectRootId::from_path(&root).unwrap();
    assert!(executor.register_actor(root_id, Arc::clone(&ctx)));
    ctx.mark_subc_bound();
    crate::data_layer::runtime::root_bound(ctx.as_ref());
    let checkout = ctx.data_checkout().unwrap();
    checkout.wait_for_memory_profile_idle_for_test();

    let (release, arm) = mpsc::channel();
    let result = configure_project_watcher(
        &ctx,
        ctx.configure_generation(),
        |startup, await_backend| {
            prepare_project_watcher_runtime(
                &ctx,
                startup,
                &root,
                Vec::new(),
                move |_, _, tx| {
                    arm.recv().map_err(|_| "attachment cancelled")?;
                    Ok::<_, &'static str>(tx)
                },
                |builder, job| builder.spawn(job),
                await_backend,
            )
        },
    );
    assert_eq!(result, Some(true));
    fs::write(
        root.join("caller.ts"),
        "import { sink } from './sink';\nexport function late() { sink(); }\n",
    )
    .unwrap();
    release.send(()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        // The daemon's maintenance drains a root only when it has work.
        if ctx.watcher_drain_has_work() {
            crate::runtime_drain::drain_watcher_events_bounded(&ctx, 0);
        }
        if let Fresh::Ready(view) = checkout.fresh_callgraph_view() {
            if view.callgraph_has_file("caller.ts") {
                break;
            }
        }
        assert!(Instant::now() < deadline, "the added caller stays unknown");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!ctx.watcher_drain_has_work(), "one comparison per watcher");
}
