use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aft::cache_freshness::{search_warm_verify_plan_for_test, seed_search_verify_memo_for_test};
use aft::commands::configure::ensure_project_watcher;
use aft::config::Config;
use aft::context::{App, AppContext};
use aft::watcher_filter::WatcherDispatchEvent;

struct EnvGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &'static str) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

/// Descriptor counting is a Unix-only observation (`/proc/self/fd`, `/dev/fd`);
/// on Windows the release is still exercised, just asserted via the watcher
/// count alone.
fn open_fd_count() -> Option<usize> {
    let fd_dir = [Path::new("/proc/self/fd"), Path::new("/dev/fd")]
        .into_iter()
        .find(|dir| dir.is_dir())?;
    Some(
        std::fs::read_dir(fd_dir)
            .expect("read process fd directory")
            .count(),
    )
}

/// What each open descriptor leads to, so that a failure names the one left over.
#[cfg(unix)]
fn open_fd_names() -> Vec<String> {
    (0..256)
        .filter(|&fd| unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1)
        .map(|fd| format!("{fd}: {}", fd_name(fd)))
        .collect()
}

#[cfg(not(unix))]
fn open_fd_names() -> Vec<String> {
    Vec::new()
}

#[cfg(target_os = "macos")]
fn fd_name(fd: i32) -> String {
    let mut path = [0u8; libc::PATH_MAX as usize];
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) } == -1 {
        return "not a file".into();
    }
    let end = path.iter().position(|&byte| byte == 0).unwrap_or(0);
    String::from_utf8_lossy(&path[..end]).into_owned()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn fd_name(fd: i32) -> String {
    std::fs::read_link(format!("/proc/self/fd/{fd}"))
        .map_or_else(|error| error.to_string(), |path| path.display().to_string())
}

// 90s: FSEvents teardown is a mach RPC that can take tens of seconds when the
// host fseventsd is saturated by other watcher-heavy processes; the assertion
// stays strict, only the settle window is generous.
const SETTLE_BUDGET: Duration = Duration::from_secs(90);

fn wait_for_watcher_count(ctx: &AppContext, expected: usize) {
    let deadline = Instant::now() + SETTLE_BUDGET;
    loop {
        let observed = ctx.watcher_registry_count();
        if observed == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "watcher count did not settle before deadline: expected={expected}, observed={observed}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_fd_count_at_most(maximum: usize, names_before: &[String]) -> Option<usize> {
    let deadline = Instant::now() + SETTLE_BUDGET;
    loop {
        let observed = open_fd_count()?;
        if observed <= maximum {
            return Some(observed);
        }
        assert!(
            Instant::now() < deadline,
            "watcher descriptors did not close before deadline: maximum={maximum}, observed={observed}, \
             new since the start: {:?}",
            open_fd_names()
                .into_iter()
                .filter(|name| !names_before.contains(name))
                .collect::<Vec<_>>()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn idle_reap_stops_real_watcher_releases_fd_and_rebind_forces_strict_verify() {
    let _serial = crate::helpers::watcher_serial_lock();
    let _watcher_enabled = EnvGuard::set("AFT_TEST_DISABLE_FILE_WATCHER", "0");
    let _sync_start = EnvGuard::set("AFT_TEST_SYNC_FILE_WATCHER_START", "1");
    let _force_reap = EnvGuard::set("AFT_TEST_ALLOW_FORCE_IDLE_REAP", "1");

    let root = tempfile::tempdir().expect("project root");
    let storage = tempfile::tempdir().expect("storage root");
    let source = root.path().join("main.rs");
    std::fs::write(&source, "fn marker() {}\n").expect("source file");
    let canonical_root = std::fs::canonicalize(root.path()).expect("canonical project root");

    let app = App::default_shared();
    let ctx = Arc::new(
        AppContext::from_app(
            app,
            crate::context_storage::isolate(Config {
                project_root: Some(canonical_root.clone()),
                storage_dir: Some(storage.path().to_path_buf()),
                indexes: aft::config::IndexesConfig {
                    trigram: true,
                    semantic: false,
                    callgraph: true,
                },
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store(),
    );
    ctx.set_canonical_cache_root(canonical_root.clone());

    let cache_file = storage.path().join("legacy-cache.bin");
    std::fs::write(&cache_file, b"legacy artifact generation").unwrap();
    assert!(seed_search_verify_memo_for_test(
        &canonical_root,
        &cache_file
    ));
    assert_eq!(
        search_warm_verify_plan_for_test(&canonical_root, &cache_file),
        "skip"
    );

    let fds_before = open_fd_count();
    let names_before = open_fd_names();
    ensure_project_watcher(&ctx);
    wait_for_watcher_count(&ctx, 1);
    let fds_with_watcher = open_fd_count();
    assert_eq!(ctx.build_status_snapshot()["runtime"]["live_watchers"], 1);

    assert!(ctx.force_idle_teardown_for_test());
    wait_for_watcher_count(&ctx, 0);
    if let Some(before) = fds_before {
        let after = wait_for_fd_count_at_most(before, &names_before);
        assert!(
            after.is_some_and(|after| after <= before),
            "watcher descriptors leaked: before={before}, live={fds_with_watcher:?}, after={after:?}"
        );
    }
    assert_eq!(
        search_warm_verify_plan_for_test(&canonical_root, &cache_file),
        "strict"
    );
    assert_eq!(ctx.build_status_snapshot()["runtime"]["live_watchers"], 0);

    ensure_project_watcher(&ctx);
    wait_for_watcher_count(&ctx, 1);
    assert_eq!(
        search_warm_verify_plan_for_test(&canonical_root, &cache_file),
        "strict"
    );

    ctx.stop_watcher_runtime_in_background();
    wait_for_watcher_count(&ctx, 0);
}

/// The paths of every event after `write` up to the one that names `last`.
fn reported_until(ctx: &AppContext, last: &Path, write: impl Fn()) -> Vec<PathBuf> {
    let deadline = Instant::now() + SETTLE_BUDGET;
    let mut reported = Vec::new();
    let mut others = Vec::new();
    write();
    while !reported.iter().any(|path| path == last) {
        let left = deadline.saturating_duration_since(Instant::now());
        let events = ctx.watcher_rx().lock().clone().expect("watcher installed");
        let Ok(event) = events.recv_timeout(left) else {
            panic!("no event names {last:?}: {reported:?}, {others:?}");
        };
        match event {
            WatcherDispatchEvent::Paths(paths)
            | WatcherDispatchEvent::ContentOnlyPaths(paths)
            | WatcherDispatchEvent::PathsWithRemovals { paths, .. } => reported.extend(paths),
            WatcherDispatchEvent::Error(error) => panic!("{error}"),
            // macOS can report the edit made before the watcher started. The
            // watcher holds its events until the rules are loaded again.
            event @ WatcherDispatchEvent::IgnoreRulesChanged { .. } => {
                others.push(event);
                ctx.rebuild_gitignore();
            }
            // Events were lost, perhaps these.
            event @ WatcherDispatchEvent::RescanRequired(_) => {
                others.push(event);
                write();
            }
            event => others.push(event),
        }
    }
    reported
}

#[test]
fn a_reopened_root_knows_its_ignore_rules_before_the_first_event() {
    let _serial = crate::helpers::watcher_serial_lock();
    let _watcher_enabled = EnvGuard::set("AFT_TEST_DISABLE_FILE_WATCHER", "0");
    let _sync_start = EnvGuard::set("AFT_TEST_SYNC_FILE_WATCHER_START", "1");
    let _force_reap = EnvGuard::set("AFT_TEST_ALLOW_FORCE_IDLE_REAP", "1");

    let project = tempfile::tempdir().expect("project root");
    let storage = tempfile::tempdir().expect("storage root");
    let root = std::fs::canonicalize(project.path()).expect("canonical project root");
    std::fs::create_dir(root.join("notes")).unwrap();
    std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
    let ctx = Arc::new(
        AppContext::from_app(
            App::default_shared(),
            crate::context_storage::isolate(Config {
                project_root: Some(root.clone()),
                storage_dir: Some(storage.path().to_path_buf()),
                ..Config::default()
            }),
        )
        .with_test_checkpoint_store(),
    );
    ctx.set_canonical_cache_root(root.clone());
    ctx.mark_subc_bound();
    ctx.rebuild_gitignore();
    ensure_project_watcher(&ctx);
    wait_for_watcher_count(&ctx, 1);

    ctx.mark_subc_unbound();
    assert!(ctx.force_idle_teardown_for_test());
    ctx.release_idle_reopenable_resources_in_background()
        .join()
        .unwrap();
    assert!(!ctx.gitignore_published(), "the rules were kept");
    wait_for_watcher_count(&ctx, 0);
    // Nobody watches while the rules change.
    std::fs::write(root.join(".gitignore"), "*.tmp\n").unwrap();

    ctx.mark_subc_bound();
    ensure_project_watcher(&ctx);
    assert!(
        ctx.gitignore_published(),
        "the watcher started before the rules were loaded"
    );
    wait_for_watcher_count(&ctx, 1);
    let (ignored, last) = (root.join("notes/a.tmp"), root.join("notes/b.log"));
    let reported = reported_until(&ctx, &last, || {
        std::fs::write(&ignored, "ignored\n").unwrap();
        std::fs::write(&last, "not ignored any more\n").unwrap();
    });
    assert!(!reported.contains(&ignored), "{reported:?}");

    ctx.stop_watcher_runtime_in_background();
    wait_for_watcher_count(&ctx, 0);
}
