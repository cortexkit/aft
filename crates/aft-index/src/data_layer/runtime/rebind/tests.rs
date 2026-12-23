use super::super::publication_fixture::{wait_until, PublicationFixture};
use super::*;
use crate::data_layer::checkout::source_work_for_test;
use crate::watcher_backend::counters::WatcherCounters;

/// A bound root, its watcher played by the test: nothing is reported unless
/// the test reports it.
struct Bound {
    fixture: PublicationFixture,
    counters: Arc<WatcherCounters>,
    watcher: Arc<AtomicBool>,
    /// The generations of the root's ignore rules and configuration.
    rules: u64,
    configured: u64,
}

impl Bound {
    fn new() -> Self {
        let fixture = PublicationFixture::new(Duration::from_secs(60), Duration::from_secs(60));
        let counters = watcher_counters_for_root(fixture.root());
        Self {
            fixture,
            counters,
            watcher: Arc::new(AtomicBool::new(true)),
            rules: 0,
            configured: 0,
        }
    }

    /// A bound root whose files were all compared since its watcher started,
    /// long enough ago that their stats prove their contents.
    fn proven() -> Self {
        let bound = Self::new();
        bound.bind();
        bound.settle();
        assert!(bound.work().rebind.lock().proven.is_some());
        bound
    }

    fn work(&self) -> &Arc<Work> {
        &self.fixture.handle.work
    }

    fn coverage(&self) -> Option<WatcherCoverage> {
        Some(WatcherCoverage {
            watcher: Arc::clone(&self.watcher),
            breaks: self.counters.reporting_breaks()?,
            rules: self.rules,
            configured: self.configured,
        })
    }

    /// As [`rebind_configured`] does for a root bound before.
    fn bind(&self) {
        self.bind_covered(self.coverage());
    }

    fn bind_covered(&self, coverage: Option<WatcherCoverage>) {
        static CONFIGURES: AtomicU64 = AtomicU64::new(1);
        let configure = CONFIGURES.fetch_add(1, Ordering::Relaxed);
        self.work().compare_for_configure(configure, coverage);
    }

    fn cookie(&self) -> PathBuf {
        let waiting = || {
            let rebind = self.work().rebind.lock();
            rebind
                .waiting
                .as_ref()
                .map(|waiting| waiting.cookie.clone())
        };
        wait_until(|| waiting().is_some_and(|cookie| cookie.exists()));
        waiting().unwrap()
    }

    /// The filter meets the waiting cookie, having noted `heard`.
    fn meet_cookie_after(&self, heard: &[PathBuf]) {
        let cookie = self.cookie();
        self.counters.note_heard(heard);
        std::fs::remove_file(&cookie).unwrap();
        assert!(self.counters.cookie_arrived(&cookie));
    }

    fn meet_cookie(&self) {
        self.meet_cookie_after(&[]);
    }

    fn settle(&self) {
        wait_until(|| !self.work().running());
    }

    /// Settles as beside a prompt watcher, which meets a cookie at once.
    /// Returns whether the bind made one. A late cookie makes the bind
    /// compare every file, which would hide that it relied on the watcher.
    fn settle_meeting_cookies(&self) -> bool {
        let made = std::cell::Cell::new(false);
        wait_until(|| {
            let waiting = self.work().rebind.lock().waiting.is_some();
            if waiting {
                made.set(true);
                self.meet_cookie();
            }
            !waiting && !self.work().running()
        });
        made.get()
    }

    fn write(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.fixture.root().join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn comparisons(&self) -> usize {
        source_work_for_test(self.fixture.root()).comparisons
    }

    fn holds(&self, relative: &str) -> bool {
        self.work()
            .checkout
            .state_now()
            .unwrap()
            .get(relative.as_bytes())
            .is_some()
    }
}

#[test]
fn a_bind_of_a_watched_root_compares_no_files() {
    let bound = Bound::proven();
    let before = bound.comparisons();
    for _ in 0..5 {
        bound.bind();
        bound.meet_cookie();
        bound.settle();
    }
    assert_eq!(bound.comparisons(), before);
}

#[test]
fn a_change_reported_before_the_cookie_is_in_the_first_ready_view() {
    let bound = Bound::proven();
    let written = bound.write("src/added.rs", "pub fn added_before_the_bind() {}\n");
    bound.bind();
    bound.cookie();
    assert!(
        matches!(
            bound.fixture.handle.fresh_view(Duration::ZERO),
            Fresh::Building
        ),
        "a query that needs exact answers waits for the cookie"
    );
    assert!(
        bound.fixture.handle.view().is_some(),
        "other queries do not"
    );
    // The watcher drain, which would record it too, has not run.
    bound.meet_cookie_after(&[written]);
    let Fresh::Ready(view) = bound.fixture.handle.fresh_view(Duration::from_secs(60)) else {
        panic!("the call graph did not get ready");
    };
    assert!(view.callgraph_has_file("src/added.rs"));
}

#[test]
fn a_late_cookie_makes_the_bind_compare_every_file() {
    let bound = Bound::proven();
    bound.write("src/unreported.rs", "pub fn unreported() {}\n");
    bound.bind();
    let cookie = bound.cookie();
    bound.settle();
    assert!(bound.holds("src/unreported.rs"));
    assert!(
        !cookie.exists(),
        "nobody else deletes a cookie that is late"
    );
}

#[test]
fn a_cookie_after_lost_events_proves_nothing() {
    let bound = Bound::proven();
    bound.write("src/dropped.rs", "pub fn dropped() {}\n");
    bound.bind();
    bound.cookie();
    bound.counters.note_reporting_break();
    bound.meet_cookie();
    bound.settle();
    assert!(bound.holds("src/dropped.rs"));
}

#[test]
fn whatever_ends_the_watchers_proof_makes_the_next_bind_compare_every_file() {
    type End = fn(&mut Bound);
    let ends: [(&str, End); 7] = [
        ("lost events or changed ignore rules", |bound| {
            bound.counters.note_reporting_break()
        }),
        ("a restarted watcher", |bound| {
            bound.watcher = Arc::new(AtomicBool::new(true))
        }),
        ("a new generation of ignore rules", |bound| bound.rules += 1),
        ("a new generation of the configuration", |bound| {
            bound.configured += 1
        }),
        ("a folder that is not watched", |bound| {
            bound.counters.set_reporting_incomplete(true)
        }),
        ("more changes than are kept one by one", |bound| {
            let root = bound.fixture.root();
            let many = (0..2_000).map(|i| root.join(format!("target/{i}")));
            bound.counters.note_heard(&many.collect::<Vec<_>>());
        }),
        ("a rule file outside the root", |bound| {
            // Stands for any of the files `OutsideRules` stats.
            let mut rebind = bound.work().rebind.lock();
            let other = tempfile::tempdir().unwrap();
            std::fs::write(other.path().join(".gitignore"), "x\n").unwrap();
            std::fs::create_dir(other.path().join("root")).unwrap();
            rebind.proven.as_mut().unwrap().rules = OutsideRules::read(&other.path().join("root"));
        }),
    ];
    let mut relied_on_the_watcher = Vec::new();
    for (what, end) in ends {
        let mut bound = Bound::proven();
        bound.write("src/unreported.rs", "pub fn unreported() {}\n");
        end(&mut bound);
        bound.bind();
        let made_a_cookie = bound.settle_meeting_cookies();
        if made_a_cookie || !bound.holds("src/unreported.rs") {
            relied_on_the_watcher.push(what);
        }
    }
    assert!(
        relied_on_the_watcher.is_empty(),
        "{relied_on_the_watcher:?}"
    );
}

#[test]
fn a_cookie_is_never_held_as_a_file_of_the_project() {
    let bound = Bound::new();
    let cookie = cookie::new_path(&bound.counters, bound.fixture.root());
    std::fs::write(&cookie, "").unwrap();
    let name = cookie.file_name().unwrap().to_str().unwrap();
    bound.write("src/other.rs", "pub fn other() {}\n");
    bound.bind();
    bound.settle();
    assert!(bound.holds("src/other.rs"));
    assert!(!bound.holds(name));
}

#[test]
fn a_root_without_a_watcher_is_compared_at_every_bind() {
    let bound = Bound::proven();
    for i in 0..2 {
        let name = format!("src/unwatched{i}.rs");
        bound.write(&name, "pub fn unwatched() {}\n");
        bound.bind_covered(None);
        bound.settle();
        assert!(bound.holds(&name));
    }
}

#[test]
fn a_whole_comparison_asked_for_replaces_the_wait_for_a_cookie() {
    let bound = Bound::proven();
    bound.write("src/lost.rs", "pub fn lost() {}\n");
    bound.bind();
    let cookie = bound.cookie();
    let started = Instant::now();
    bound.fixture.handle.rescan();
    bound.settle();
    assert!(bound.holds("src/lost.rs"));
    assert!(started.elapsed() < COOKIE_WAIT, "it does not wait first");
    assert!(!cookie.exists());
}

#[test]
fn a_bind_during_a_wait_gets_a_cookie_of_its_own() {
    let bound = Bound::proven();
    bound.bind();
    let first = bound.cookie();
    bound.bind();
    bound.meet_cookie();
    wait_until(|| {
        let rebind = bound.work().rebind.lock();
        rebind
            .waiting
            .as_ref()
            .is_some_and(|waiting| waiting.cookie != first)
    });
    assert!(bound.fixture.handle.view().unwrap().rescanning());
    let before = bound.comparisons();
    bound.meet_cookie();
    bound.settle();
    assert_eq!(bound.comparisons(), before);
}

#[cfg(unix)]
#[test]
fn a_heard_name_that_is_not_text_makes_the_bind_compare_every_file() {
    use std::os::unix::ffi::OsStrExt;
    let bound = Bound::proven();
    bound.write("src/unreported.rs", "pub fn unreported() {}\n");
    bound.bind();
    let name = std::ffi::OsStr::from_bytes(b"src/\xff.rs");
    bound.meet_cookie_after(&[bound.fixture.root().join(name)]);
    bound.settle();
    assert!(bound.holds("src/unreported.rs"));
}

#[test]
fn what_a_whole_comparison_covered_is_not_compared_again() {
    let bound = Bound::proven();
    let written = bound.write("src/heard.rs", "pub fn heard() {}\n");
    bound.counters.note_heard(&[written]);
    bound.bind_covered(None);
    bound.settle();
    assert!(bound.holds("src/heard.rs"));
    assert!(bound.counters.take_heard().is_empty());
}

#[cfg(unix)]
#[test]
fn a_folder_that_becomes_readable_is_found_at_the_next_bind() {
    use std::os::unix::fs::PermissionsExt;
    let bound = Bound::new();
    bound.write("closed/inside.rs", "pub fn inside() {}\n");
    let closed = bound.fixture.root().join("closed");
    let allow = |mode| {
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o000);
    if std::fs::read_dir(&closed).is_ok() {
        // The superuser reads it anyway.
        return;
    }
    bound.bind();
    bound.settle();
    allow(0o755);
    assert!(!bound.holds("closed/inside.rs"));
    bound.bind();
    bound.meet_cookie();
    bound.settle();
    assert!(bound.holds("closed/inside.rs"));
}

#[test]
fn an_old_proof_is_renewed_in_the_background() {
    let bound = Bound::proven();
    let Some(old) = Instant::now().checked_sub(WHOLE_COMPARISON_EVERY) else {
        return;
    };
    bound.work().rebind.lock().proven.as_mut().unwrap().at = old;
    bound.write("src/unreported.rs", "pub fn unreported() {}\n");
    let before = bound.comparisons();
    bound.bind();
    bound.meet_cookie();
    bound.settle();
    wait_until(|| bound.holds("src/unreported.rs"));
    wait_until(|| !bound.work().comparing_in_background.load(Ordering::Acquire));
    assert!(bound.comparisons() > before);
    let renewed = bound.work().rebind.lock().proven.as_ref().unwrap().at;
    assert!(renewed > old + WHOLE_COMPARISON_EVERY / 2);
    assert!(bound.work().rebind.lock().late_reports.is_some());
}

#[test]
fn unreported_changes_are_named_by_kind() {
    let bound = Bound::proven();
    let state = || bound.work().checkout.state_now().unwrap();
    let before = state();
    bound.write(".config/tool.toml", "a = 1\n");
    bound.write("src/new.rs", "pub fn new() {}\n");
    bound.write("src/told/a.rs", "pub fn a() {}\n");
    std::fs::remove_file(bound.fixture.root().join("Cargo.toml")).unwrap();
    let changed = bound.work().checkout.rescan_on_one_thread().unwrap();
    let after = state();
    assert_eq!(
        unreported_kinds(
            &changed,
            &BTreeSet::from([b"src/told".to_vec()]),
            Some(&before),
            Some(&after)
        )
        .unwrap(),
        "new .rs file (1), new .toml file in .config (1), removed .toml file (1)"
    );
    let reported = changed.iter().cloned().collect();
    assert_eq!(
        unreported_kinds(&changed, &reported, Some(&before), Some(&after)),
        None
    );
}

#[test]
fn a_failed_comparison_ends_the_watchers_proof() {
    let bound = Bound::proven();
    let root = bound.fixture.root().to_path_buf();
    let away = root.with_extension("away");
    std::fs::rename(&root, &away).unwrap();
    bound.bind_covered(None);
    wait_until(|| bound.work().checkout.status().uncompared);
    std::fs::rename(&away, &root).unwrap();
    bound.write("src/missed.rs", "pub fn missed() {}\n");
    assert!(bound.work().rebind.lock().proven.is_none());

    bound.bind();
    bound.settle();
    assert!(bound.holds("src/missed.rs"));
}

#[test]
fn a_configure_asks_once() {
    let bound = Bound::new();
    let work = bound.work();
    assert!(!work.configures_have_asked(0));
    work.compare_for_configure(1, None);
    assert!(work.configures_have_asked(1));
    // One that found the checkout held by another thread asked for nothing.
    assert!(!work.configures_have_asked(2));
}
