//! An evicted root gives up its ignore rules, and nothing takes their absence
//! for "this project ignores nothing".

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::config::Config;
use crate::context::AppContext;
use crate::watcher_filter::queued_path_is_ignored_by_matcher;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    ctx: Arc<AppContext>,
}

impl Fixture {
    fn new(rules: Option<&str>) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("generated")).unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        for file in ["generated/out.rs", "src/lib.rs"] {
            std::fs::write(root.join(file), "fn f() {}\n").unwrap();
        }
        if let Some(rules) = rules {
            std::fs::write(root.join(".gitignore"), rules).unwrap();
        }
        let ctx = Arc::new(AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config {
                project_root: Some(root.clone()),
                ..Config::default()
            },
        ));
        ctx.set_canonical_cache_root(root.clone());
        ctx.rebuild_gitignore();
        Self {
            _temp: temp,
            root,
            ctx,
        }
    }

    /// As the idle reaper does once the root's time is up, without the indexes:
    /// this root has none, and their release tries a lock of the whole process
    /// that tests beside this one hold for a moment.
    fn evict(&self) {
        self.ctx.mark_subc_unbound();
        self.ctx.stop_watcher_runtime_in_background();
        self.ctx.invalidate_artifacts_after_watcher_gap();
        self.ctx
            .release_idle_reopenable_resources_in_background()
            .join()
            .unwrap();
    }

    fn ignored(&self, file: &str) -> bool {
        crate::runtime_drain::watcher_path_is_ignored_by_current_matcher(
            &self.ctx,
            &self.root.join(file),
        )
    }
}

#[test]
fn a_late_event_of_an_evicted_root_is_judged_by_its_rules() {
    let fixture = Fixture::new(Some("generated/\n"));
    let ctx = &fixture.ctx;
    // What a watcher that is still stopping holds.
    let stopping = ctx.shared_gitignore();
    let matcher = Arc::downgrade(&ctx.gitignore().unwrap());

    fixture.evict();
    assert!(
        !ctx.gitignore_published(),
        "an evicted root still says its rules are known"
    );
    assert!(ctx.gitignore_inputs.lock().is_none());
    let late = fixture.root.join("generated/out.rs");
    assert!(
        queued_path_is_ignored_by_matcher(&stopping, &late),
        "a stopping watcher read \"nothing is ignored\""
    );
    drop(stopping);
    assert!(matcher.upgrade().is_none(), "something keeps the old rules");

    // An event that reaches the root itself after the eviction, while no
    // route has it open.
    assert!(ctx.subc_unbound_quiesced());
    assert!(fixture.ignored("generated/out.rs"));
    assert!(!fixture.ignored("src/lib.rs"));
}

#[test]
fn a_reopened_root_reads_the_rules_as_they_are_then() {
    let fixture = Fixture::new(Some("generated/\n"));
    let ctx = &fixture.ctx;
    let generation = ctx.gitignore_generation().load(Ordering::SeqCst);
    fixture.evict();
    std::fs::write(fixture.root.join(".gitignore"), "src/\n").unwrap();

    ctx.mark_subc_bound();
    ctx.reload_given_up_ignore_rules();
    assert!(ctx.gitignore_published());
    assert!(ctx.gitignore_generation().load(Ordering::SeqCst) > generation);
    // The new watcher takes its handle after the reload.
    let handle = ctx.shared_gitignore();
    assert!(!queued_path_is_ignored_by_matcher(
        &handle,
        &fixture.root.join("generated/out.rs")
    ));
    assert!(queued_path_is_ignored_by_matcher(
        &handle,
        &fixture.root.join("src/lib.rs")
    ));
    // Later rule changes reach that watcher through the same handle.
    std::fs::write(fixture.root.join(".gitignore"), "generated/\n").unwrap();
    ctx.rebuild_gitignore();
    assert!(queued_path_is_ignored_by_matcher(
        &handle,
        &fixture.root.join("generated/out.rs")
    ));
}

#[test]
fn an_open_root_and_a_root_without_rules_give_up_nothing() {
    let open = Fixture::new(Some("generated/\n"));
    open.ctx
        .release_idle_reopenable_resources_in_background()
        .join()
        .unwrap();
    assert!(open.ctx.gitignore_published());
    assert!(open.ctx.gitignore_inputs.lock().is_some());

    let plain = Fixture::new(None);
    let walks = AppContext::ignore_walks_on_current_thread_for_test();
    plain.ctx.set_gitignore(None);
    plain.evict();
    assert!(plain.ctx.gitignore_published());
    assert!(plain.ctx.gitignore().is_none());
    assert_eq!(
        AppContext::ignore_walks_on_current_thread_for_test(),
        walks,
        "a root without rules has nothing to load again"
    );
}
