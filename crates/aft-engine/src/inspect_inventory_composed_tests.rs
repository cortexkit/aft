use crate::inspect::inventory::BACKGROUND_JOB_LISTING_HOOK;
use crate::path_identity::canonicalize_normalized;
use aft_inspect::inspect::compatibility_test::InspectManagerTest;
use std::{path::Path, sync::Arc};

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

/// A context ready to start the status bar's background TODO refresh,
/// with the refresh due now.
fn todo_refresh_context(root: &Path) -> Arc<crate::context::AppContext> {
    let ctx = Arc::new(crate::context::AppContext::new(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.to_path_buf()),
            ..crate::config::Config::default()
        },
    ));
    ctx.set_harness(crate::harness::Harness::Opencode);
    let configured_at = std::time::Instant::now()
        .checked_sub(
            crate::inspect::tier2_scheduler::TIER2_REFRESH_COLD_CACHE_DELAY
                + std::time::Duration::from_secs(1),
        )
        .unwrap();
    ctx.reset_tier2_refresh_scheduler_at(configured_at);
    ctx
}

/// Listing the files can walk the whole repository, so it must not hold
/// the root lifecycle lock: an unbind during the listing finishes at once,
/// and the listed work is then not enqueued for the unbound root.
#[test]
fn background_todo_refresh_lists_files_outside_the_lifecycle_lock() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let temp = tempfile::tempdir().unwrap();
    let root = canonicalize_normalized(temp.path());
    write(&root, "src/lib.rs", "// TODO: listed\n");

    // Control: with nothing unbinding the root, the refresh lists the
    // files and enqueues a job whose completion arrives.
    let control = todo_refresh_context(&root);
    let control_listed = Arc::new(AtomicBool::new(false));
    let hook_listed = Arc::clone(&control_listed);
    BACKGROUND_JOB_LISTING_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || hook_listed.store(true, Ordering::SeqCst)));
    });
    assert!(control
        .tick_tier2_refresh_scheduler_at(std::time::Instant::now(), 0)
        .is_some());
    BACKGROUND_JOB_LISTING_HOOK.with(|hook| hook.borrow_mut().take());
    assert!(
        control_listed.load(Ordering::SeqCst),
        "the control never listed files"
    );
    let todos = crate::inspect_category::InspectCategory::Todos;
    let absent = crate::inspect::InspectBuilderState::Absent;
    let enqueued = |ctx: &crate::context::AppContext| {
        ctx.inspect_manager().has_pending_completions()
            || ctx.inspect_manager().tier2_builder_state(todos) != absent
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !enqueued(&control) {
        assert!(
            std::time::Instant::now() < deadline,
            "the control job never ran"
        );
        std::thread::yield_now();
    }

    let ctx = todo_refresh_context(&root);
    assert!(ctx.request_tier2_refresh_pull());
    let listed = Arc::new(AtomicBool::new(false));
    let unbound_while_listing = Arc::new(AtomicBool::new(false));
    let (hook_ctx, hook_listed, hook_unbound) = (
        Arc::clone(&ctx),
        Arc::clone(&listed),
        Arc::clone(&unbound_while_listing),
    );
    BACKGROUND_JOB_LISTING_HOOK.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            hook_listed.store(true, Ordering::SeqCst);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                hook_ctx.mark_subc_unbound();
                let _ = done_tx.send(());
            });
            // The bound only stops a broken build from hanging: an unbind
            // that waits for this listing never finishes inside it.
            let finished = done_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .is_ok();
            hook_unbound.store(finished, Ordering::SeqCst);
        }));
    });
    assert_eq!(
        ctx.tick_tier2_refresh_scheduler_at(std::time::Instant::now(), 0),
        None
    );
    BACKGROUND_JOB_LISTING_HOOK.with(|hook| hook.borrow_mut().take());
    assert!(
        listed.load(Ordering::SeqCst),
        "the refresh never listed files"
    );
    assert!(
        unbound_while_listing.load(Ordering::SeqCst),
        "unbinding the root waited for the file listing"
    );
    assert!(
        !enqueued(&ctx),
        "work listed before an unbind was enqueued for the unbound root"
    );
    assert!(
        ctx.tier2_pull_demand_pending(),
        "admission did not accept the pull"
    );
}
