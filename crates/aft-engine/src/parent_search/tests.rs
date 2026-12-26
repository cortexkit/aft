//! Unit tests for parent folder discovery and the session registry.

use super::*;

#[cfg(unix)]
#[test]
fn discovery_skips_repositories_on_different_devices() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("local"));
    git_init(&root.join("mounted").join("external"));
    crate::watcher_filter::EXCLUSION_TEST_DEVICE
        .with(|device| *device.borrow_mut() = Some(root.join("mounted")));
    let found = walk(&root, MAX_DISCOVERY_ENTRIES, &|_| false);
    crate::watcher_filter::EXCLUSION_TEST_DEVICE.with(|device| *device.borrow_mut() = None);
    assert_eq!(found.repositories, vec![root.join("local")]);
}

fn git_init(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    // Discovery only looks for the `.git` marker, so an empty one suffices.
    std::fs::create_dir_all(dir.join(".git")).unwrap();
}

#[test]
fn discovery_finds_children_and_reports_the_rest_as_skipped_and_outside() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    for name in ["b", "a", "c"] {
        git_init(&root.join(name));
    }
    git_init(&root.join("group").join("nested"));
    std::fs::write(root.join("notes.md"), "notes").unwrap();
    std::fs::create_dir_all(root.join("node_modules").join("pkg")).unwrap();
    std::fs::create_dir_all(root.join(".hidden")).unwrap();
    git_init(&root.join(".hidden").join("repo"));

    let found = discover(&root, 3).unwrap();
    assert_eq!(
        found.children,
        vec![root.join("a"), root.join("b"), root.join("c")]
    );
    assert_eq!(found.skipped, vec![root.join("group").join("nested")]);
    assert_eq!(found.outside, vec![root.join("notes.md")]);
}

#[test]
fn discovery_refuses_checkouts_and_folders_without_repositories() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    assert!(discover(&root, DEFAULT_MAX_CHILD_REPOS).is_none());
    git_init(&root.join("child"));
    assert!(discover(&root, DEFAULT_MAX_CHILD_REPOS).is_some());
    // A subfolder of a checkout keeps the checkout's own indexes.
    assert!(discover(&root.join("child"), DEFAULT_MAX_CHILD_REPOS).is_none());
    std::fs::create_dir_all(root.join("child").join("src")).unwrap();
    assert!(discover(&root.join("child").join("src"), DEFAULT_MAX_CHILD_REPOS).is_none());
}

#[test]
fn default_cap_covers_the_operators_projects_folder() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    for index in 0..39 {
        git_init(&root.join(format!("repo-{index:02}")));
    }
    let found = discover(&root, DEFAULT_MAX_CHILD_REPOS).unwrap();
    assert_eq!(found.children.len(), 39);
    assert!(found.skipped.is_empty());
    let capped = discover(&root, 32).unwrap();
    assert_eq!(capped.children.len(), 32);
    assert_eq!(capped.skipped.len(), 7);
}

fn context() -> crate::context::AppContext {
    crate::context::AppContext::new(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config::default(),
    )
}

const PLANES: RequestedPlanes = RequestedPlanes {
    trigram: true,
    semantic: false,
    callgraph: true,
};

fn vault_embedding_config(address: std::net::SocketAddr) -> crate::config::Config {
    let mut config = crate::config::Config::default();
    config.semantic.backend = crate::config::SemanticBackend::OpenAiCompatible;
    config.semantic.base_url = Some(format!("http://{address}/v1"));
    config.semantic.model = "test-model".into();
    config.semantic.api_key = Some(serde_json::from_str(r#""{vault:test}""#).unwrap());
    config
}

#[test]
fn semantic_recovers_after_the_first_vault_read_finishes() {
    use aft_base::provider_vault::{
        ProviderVault, ReadError, VaultCredential, VaultFuture, VaultSource,
    };
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    struct Vault(Mutex<Option<tokio::sync::oneshot::Receiver<()>>>);
    impl VaultSource for Vault {
        fn read_key<'a>(&'a self, _: &'a str) -> VaultFuture<'a, VaultCredential> {
            let first_read = self.0.lock().unwrap().take();
            Box::pin(async move {
                if let Some(first_read) = first_read {
                    first_read.await.unwrap();
                    return Err(ReadError::Unavailable);
                }
                VaultCredential::from_payload(b"test-key", 1)
            })
        }

        fn report_auth_failure<'a>(&'a self, _: &'a str, _: u64) -> VaultFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("child"));
    let storage = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (release_read, first_read) = tokio::sync::oneshot::channel();
    let vault = ProviderVault::new(
        Arc::new(Vault(Mutex::new(Some(first_read)))),
        runtime.handle().clone(),
    );
    let mut config = vault_embedding_config(address);
    config.attach_provider_vault(Some(&vault));

    let ctx = context();
    assert!(prepare(
        &ctx,
        &root,
        RequestedPlanes {
            semantic: true,
            ..PLANES
        }
    ));
    assert!(activate(&ctx, &root, storage.path(), &config.semantic));
    let session = session_for_root(&root).unwrap();
    assert!(session.wait_rounds(1, Duration::from_secs(10)));
    assert!(
        matches!(session.embedding().semantic(), Plane::Loading),
        "the first open must leave meaning retryable while its vault key is pending"
    );
    release_read.send(()).unwrap();

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "dimension probe never arrived");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("provider accept failed: {error}"),
        }
    };
    // On Windows, accepted sockets can inherit the listener's nonblocking mode.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(&stream);
    let mut authorized = false;
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            authorized |=
                name.eq_ignore_ascii_case("authorization") && value.trim() == "Bearer test-key";
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
    }
    assert!(authorized);
    reader.read_exact(&mut vec![0; length]).unwrap();
    let body = r#"{"data":[{"embedding":[1.0,0.0]}]}"#;
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();

    while session.embedding().semantic().ready().is_none() {
        assert!(Instant::now() < deadline, "meaning never finished loading");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn semantic_keeps_permanent_vault_refusals_as_gaps() {
    use aft_base::provider_vault::{
        ProviderVault, ReadError, VaultCredential, VaultFuture, VaultSource,
    };

    struct Vault(ReadError);
    impl VaultSource for Vault {
        fn read_key<'a>(&'a self, _: &'a str) -> VaultFuture<'a, VaultCredential> {
            Box::pin(async { Err(self.0) })
        }

        fn report_auth_failure<'a>(&'a self, _: &'a str, _: u64) -> VaultFuture<'a, ()> {
            Box::pin(async { Ok(()) })
        }
    }

    // Refusals count as temporary for the first 30 seconds, so the clock is
    // paused: it jumps ahead whenever every task only waits for a timer.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    for refusal in [ReadError::NotGranted, ReadError::NotFound] {
        let vault = ProviderVault::new(Arc::new(Vault(refusal)), runtime.handle().clone());
        let mut config = vault_embedding_config("127.0.0.1:1".parse().unwrap());
        config.attach_provider_vault(Some(&vault));
        let key = config
            .semantic
            .api_key
            .as_ref()
            .unwrap()
            .vault()
            .unwrap()
            .held()
            .unwrap()
            .upgrade()
            .unwrap();
        runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
            while key.cached_failure() != Some(refusal) {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "vault refusal never arrived"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        let plane = worker::open_semantic(root.path(), &config.semantic, None);
        let Plane::Gap(reason) = plane else {
            panic!("a vault refusal must leave a meaning gap: {refusal:?}");
        };
        assert!(
            reason.contains("CortexKit vault has no usable embedding API key"),
            "{reason}"
        );
    }
}

/// A folder's session outlives the apps that join it, so a changed model has to
/// reach it with the next app that connects. What an app sets only for its own
/// searches must not load the model again.
#[test]
fn a_connecting_app_brings_its_changed_model_to_an_open_folder() {
    use crate::config::{SemanticBackend, SemanticBackendConfig};
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("child"));
    let storage = tempfile::tempdir().unwrap();
    let (base_url, _gate) =
        crate::data_layer::meaning_query::test_support::serve("this test holds no request");
    let mut settings = SemanticBackendConfig {
        backend: SemanticBackend::OpenAiCompatible,
        base_url: Some(base_url),
        model: "first-model".into(),
        ..SemanticBackendConfig::default()
    };
    let connect = |settings: &SemanticBackendConfig| {
        let ctx = context();
        let planes = RequestedPlanes {
            semantic: true,
            ..PLANES
        };
        assert!(prepare_for_test(&root, planes));
        assert!(activate(&ctx, &root, storage.path(), settings));
        ctx
    };
    let _first = connect(&settings);
    let session = session_for_root(&root).unwrap();
    let loaded = || {
        wait_for("the model", || {
            session.embedding().semantic().ready().is_some()
        });
        let plane = session.embedding().semantic();
        Arc::clone(plane.ready().unwrap())
    };
    let model = loaded();
    assert_eq!(model.fingerprint.model, "first-model");

    let _second = connect(&SemanticBackendConfig {
        query_timeout_ms: 9_000,
        query_instruction: "Find matching code.".into(),
        route_harness: Some("pi".into()),
        ..settings.clone()
    });
    assert!(
        Arc::ptr_eq(&model, &loaded()),
        "another app's own search settings loaded the model again"
    );

    settings.model = "second-model".into();
    let _third = connect(&settings);
    assert!(Arc::ptr_eq(&session, &session_for_root(&root).unwrap()));
    assert_eq!(loaded().fingerprint.model, "second-model");
}

fn wait_stopped(session: &ParentSession) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !session.stopped() {
        assert!(
            Instant::now() < deadline,
            "the parent session never stopped"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn session_stops_when_its_only_context_binds_another_root() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("child"));
    let storage = tempfile::tempdir().unwrap();
    let semantic = crate::config::SemanticBackendConfig::default();
    let first = context();
    let second = context();
    assert!(prepare(&first, &root, PLANES));
    assert!(activate(&first, &root, storage.path(), &semantic));
    assert!(prepare(&second, &root, PLANES));
    assert!(activate(&second, &root, storage.path(), &semantic));
    let session = session_for_root(&root).unwrap();
    // One holder leaves: the other still holds the session.
    release_context_except(&first, &root.join("child"));
    assert!(session.wait_rounds(1, Duration::from_secs(30)));
    std::thread::sleep(Duration::from_millis(600));
    assert!(!session.stopped());
    // The last holder binds another root: the session stops and leaves the
    // registry.
    release_context_except(&second, &root.join("child"));
    wait_stopped(&session);
    assert!(session_for_root(&root).is_none());
}

#[test]
fn session_stops_when_its_context_is_dropped() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("child"));
    let storage = tempfile::tempdir().unwrap();
    let semantic = crate::config::SemanticBackendConfig::default();
    let ctx = context();
    assert!(prepare(&ctx, &root, PLANES));
    assert!(activate(&ctx, &root, storage.path(), &semantic));
    let session = session_for_root(&root).unwrap();
    drop(ctx);
    wait_stopped(&session);
    assert!(session_for_root(&root).is_none());
}

#[test]
fn discovery_limits_stop_the_directory_iterator_before_sorting() {
    use std::cell::Cell;

    let visits = Cell::new(0);
    let entries = || {
        (0..10).map(|i| {
            visits.set(visits.get() + 1);
            if i == 0 {
                Err(())
            } else {
                Ok(i)
            }
        })
    };
    let mut remaining = 3;
    assert_eq!(
        read_discovery_entries(entries(), &mut remaining, || false),
        [1, 2]
    );
    assert_eq!(visits.get(), 3);
    assert_eq!(remaining, 0);

    visits.set(0);
    let mut remaining = 10;
    assert_eq!(
        read_discovery_entries(entries(), &mut remaining, || visits.get() >= 2),
        [1]
    );
    assert_eq!(visits.get(), 2);
    assert_eq!(remaining, 8);
}

#[test]
fn exhausted_discovery_discloses_uncertain_scope_not_known_children() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    // Only one child is read, independently of filesystem enumeration order.
    git_init(&root.join("one"));
    git_init(&root.join("two"));
    let found = discover_with_limit(&root, DEFAULT_MAX_CHILD_REPOS, 1).unwrap();
    assert!(found.entry_limit_reached);
    assert_eq!(found.children.len(), 1);
    let mut gaps = query::Gaps::default();
    gaps.discovery_scope(&found, &found.children[0].join("src"));
    assert!(gaps.into_values().is_empty());

    let absent = if found.children[0].ends_with("one") {
        "two"
    } else {
        "one"
    };
    let mut gaps = query::Gaps::default();
    gaps.discovery_scope(&found, &root.join(absent));
    let mut reply = serde_json::json!({"complete": true, "text": "No matches"});
    query::attach_search_gaps(&mut reply, gaps.into_values());
    assert_eq!(reply["complete"], false);
    assert_eq!(reply["gaps"][0]["kind"], "parent_discovery_entry_limit");
    assert_eq!(reply["gaps"][0]["path"], absent);
    assert_eq!(reply["text"], format!("(Parent folder: not covered by this answer:\n- {absent}: AFT stopped looking for repositories here after 20,000 entries, so some repositories in this folder were not searched.)\n\nNo matches"));
}

#[test]
fn configure_probe_is_bounded_by_wall_clock_time() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    for index in 0..20 {
        std::fs::create_dir_all(root.join(format!("plain-{index:02}"))).unwrap();
    }
    git_init(&root.join("zz-repo"));
    set_discovery_entry_delay(&root, Duration::from_millis(50));
    let started = Instant::now();
    // The only repository sorts last, past the budget: the probe gives up
    // and the root keeps its own index rather than stalling configure.
    assert!(!prepare_with_budget(
        &root,
        PLANES,
        Duration::from_millis(200)
    ));
    assert!(started.elapsed() < Duration::from_millis(600));
    set_discovery_entry_delay(&root, Duration::ZERO);
    assert!(prepare_with_budget(
        &root,
        PLANES,
        Duration::from_millis(200)
    ));
}

fn gaps_in(coverage: &Coverage, scope: &Path) -> Vec<(String, String)> {
    let mut gaps = query::Gaps::default();
    gaps.scope(coverage, scope);
    let text = |gap: &serde_json::Value, key: &str| gap[key].as_str().unwrap().to_string();
    gaps.into_values()
        .iter()
        .map(|gap| (text(gap, "path"), text(gap, "reason")))
        .collect()
}

fn gap(path: &str, reason: &str) -> (String, String) {
    (path.into(), reason.into())
}

const OUTSIDE: &str =
    "holds files outside every child repository; a parent folder searches only its repositories";
const MORE_OUTSIDE: &str = "holds more files outside every child repository than AFT lists; a parent folder searches only its repositories";
const CHECKING: &str =
    "AFT is still checking this path for new repositories, so any in it were not searched yet.";

/// A session on `root` whose first round ended, held by the returned context.
fn started_session(
    root: &Path,
    storage: &Path,
) -> (crate::context::AppContext, Arc<ParentSession>) {
    let ctx = context();
    let semantic = crate::config::SemanticBackendConfig::default();
    assert!(prepare_for_test(root, PLANES));
    assert!(activate(&ctx, root, storage, &semantic));
    let session = session_for_root(root).unwrap();
    assert!(session.wait_rounds(1, Duration::from_secs(30)));
    (ctx, session)
}

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} never happened");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_repository_added_later_is_a_gap_until_it_is_served() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let first = root.join("first");
    git_init(&first);
    let storage = tempfile::tempdir().unwrap();
    let (_ctx, session) = started_session(&root, storage.path());
    let served = session.child_for(&first).unwrap();
    assert!(gaps_in(&session.coverage(), &root).is_empty());

    let hold = hold_discovery_for_test(&root);
    let second = root.join("second");
    git_init(&second);
    let file = second.join("lib.ts");
    session.note_paths(&[second.clone(), file.clone(), first.join("edited.ts")]);
    assert!(hold.wait_until_started(Duration::from_secs(30)));
    let coverage = session.coverage();
    assert!(session.child_for(&file).is_none());
    assert_eq!(gaps_in(&coverage, &root), [gap("second", CHECKING)]);
    assert_eq!(
        gaps_in(&coverage, &second.join("src")),
        [gap("second", CHECKING)]
    );
    assert!(gaps_in(&coverage, &first.join("src")).is_empty());

    drop(hold);
    wait_for("the new child", || session.child_for(&file).is_some());
    wait_for("the end of the gap", || {
        gaps_in(&session.coverage(), &root).is_empty()
    });
    assert_eq!(session.children().len(), 2);
    assert!(
        Arc::ptr_eq(&served, &session.child_for(&first).unwrap()),
        "a child already served was replaced, which reloads its indexes"
    );
}

#[test]
fn a_change_behind_a_running_walk_is_a_gap_until_the_next_walk() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("first"));
    let last = root.join("last");
    std::fs::create_dir(&last).unwrap();
    let storage = tempfile::tempdir().unwrap();
    let (_ctx, session) = started_session(&root, storage.path());
    let walk_now = || {
        session.walk_now.store(true, Ordering::SeqCst);
        session.wake();
    };

    let running = hold_discovery_for_test(&last);
    walk_now();
    assert!(running.wait_until_started(Duration::from_secs(30)));
    // The walk has listed the parent folder already, so it misses this one.
    let added = root.join("added");
    git_init(&added);
    session.note_paths(std::slice::from_ref(&added));
    assert_eq!(
        gaps_in(&session.coverage(), &root),
        [gap("added", CHECKING)]
    );

    // The next walk starts only after the running one's result is stored.
    let next = hold_discovery_for_test(&root);
    walk_now();
    drop(running);
    assert!(next.wait_until_started(Duration::from_secs(30)));
    assert!(session.child_for(&added).is_none());
    assert_eq!(
        gaps_in(&session.coverage(), &root),
        [gap("added", CHECKING)],
        "a walk settled a change it had not looked at"
    );

    drop(next);
    wait_for("the new child", || session.child_for(&added).is_some());
    wait_for("the end of the gap", || {
        gaps_in(&session.coverage(), &root).is_empty()
    });
}

#[test]
fn lost_watcher_events_leave_the_whole_folder_unchecked() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("first"));
    let storage = tempfile::tempdir().unwrap();
    let (_ctx, session) = started_session(&root, storage.path());
    let hold = hold_discovery_for_test(&root);
    session.note_lost_events();
    assert!(hold.wait_until_started(Duration::from_secs(30)));
    let coverage = session.coverage();
    assert_eq!(gaps_in(&coverage, &root), [gap(".", CHECKING)]);
    assert_eq!(gaps_in(&coverage, &root.join("new")), [gap(".", CHECKING)]);
    assert!(gaps_in(&coverage, &root.join("first")).is_empty());
    drop(hold);
    wait_for("the end of the gap", || {
        gaps_in(&session.coverage(), &root).is_empty()
    });
}

#[test]
fn an_idle_watched_folder_is_walked_once() {
    use crate::watcher_backend::counters::{watcher_counters_for_root, LiveWatch};
    set_default_refresh_interval(Duration::from_millis(100));
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("first"));
    let storage = tempfile::tempdir().unwrap();
    let watch = LiveWatch::new(watcher_counters_for_root(&root));
    let (_ctx, session) = started_session(&root, storage.path());
    assert!(session.wait_rounds(session.rounds() + 5, Duration::from_secs(30)));
    assert_eq!(
        session.walks(),
        1,
        "an idle session walked its folder again"
    );
    // Once the watch ends, only the regular check can find a repository.
    drop(watch);
    git_init(&root.join("second"));
    wait_for("the new child", || session.children().len() == 2);
}

#[test]
fn attaching_a_watcher_walks_without_the_pause_after_a_slow_walk() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("first"));
    let storage = tempfile::tempdir().unwrap();
    // A first walk this slow is followed by a pause of at least 25 seconds.
    set_discovery_entry_delay(&root, Duration::from_millis(500));
    let (_ctx, session) = started_session(&root, storage.path());
    set_discovery_entry_delay(&root, Duration::ZERO);
    git_init(&root.join("second"));
    let attached = Instant::now();
    watcher_attached(&root);
    wait_for("the new child", || session.children().len() == 2);
    assert!(attached.elapsed() < Duration::from_secs(20));
}

#[test]
fn a_repository_added_while_nothing_watches_is_found_by_the_regular_check() {
    set_default_refresh_interval(Duration::from_millis(100));
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("first"));
    let storage = tempfile::tempdir().unwrap();
    let (_ctx, session) = started_session(&root, storage.path());
    git_init(&root.join("second"));
    wait_for("the new child", || session.children().len() == 2);
    std::fs::remove_dir_all(root.join("second")).unwrap();
    wait_for("the removal", || session.children().len() == 1);
}

#[test]
fn a_later_walk_keeps_the_children_it_already_serves() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let (new, served) = (root.join("a-new"), root.join("b-served"));
    git_init(&new);
    git_init(&served);
    let known = std::slice::from_ref(&served);

    // The new repository sorts first but doesn't push the served one out.
    let found = find_repositories(&root, 1, MAX_DISCOVERY_ENTRIES, known).unwrap();
    assert_eq!(found.children, [served.clone()]);
    assert_eq!(found.skipped, [new.clone()]);
    // A walk that stops early keeps it too.
    let found = find_repositories(&root, 4, 1, known).unwrap();
    assert!(found.entry_limit_reached);
    assert!(found.children.contains(&served));
    // A folder that is no repository any more does not stay.
    std::fs::remove_dir_all(served.join(".git")).unwrap();
    let found = find_repositories(&root, 4, MAX_DISCOVERY_ENTRIES, known).unwrap();
    assert_eq!(found.children, [new]);
    // A folder that cannot be read says nothing about its repositories.
    let gone = root.join("gone");
    assert!(find_repositories(&gone, 4, MAX_DISCOVERY_ENTRIES, known).is_none());
}

#[test]
fn entries_past_the_outside_limit_are_disclosed() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("child"));
    git_init(&root.join("zz-group").join("nested"));
    for index in 0..MAX_OUTSIDE_PATHS {
        std::fs::write(root.join(format!("notes-{index}.md")), "notes").unwrap();
    }
    let settled = |found| Coverage {
        discovery: Some(Arc::new(found)),
        unchecked: Vec::new(),
    };
    let coverage = settled(discover(&root, DEFAULT_MAX_CHILD_REPOS).unwrap());
    // At the limit exactly, every entry is named.
    let named = gaps_in(&coverage, &root);
    assert_eq!(named.len(), MAX_OUTSIDE_PATHS);
    assert!(named.iter().all(|(_, reason)| reason == OUTSIDE));

    std::fs::create_dir(root.join("scripts")).unwrap();
    std::fs::write(root.join("scripts/run.sh"), "echo hello\n").unwrap();
    std::fs::write(root.join("zz-group/notes.md"), "notes").unwrap();
    let coverage = settled(discover(&root, DEFAULT_MAX_CHILD_REPOS).unwrap());
    let whole = gaps_in(&coverage, &root);
    assert_eq!(whole.len(), MAX_OUTSIDE_PATHS + 1);
    assert!(whole.contains(&gap(".", MORE_OUTSIDE)));
    assert_eq!(
        gaps_in(&coverage, &root.join("scripts")),
        [gap("scripts", OUTSIDE)]
    );
    assert_eq!(
        gaps_in(&coverage, &root.join("zz-group")),
        [gap(".", MORE_OUTSIDE)]
    );
    assert!(gaps_in(&coverage, &root.join("child")).is_empty());
}

#[test]
fn a_named_folder_no_child_covers_is_a_gap() {
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("child"));
    std::fs::create_dir(root.join(".hidden")).unwrap();
    let coverage = Coverage {
        discovery: discover(&root, DEFAULT_MAX_CHILD_REPOS).map(Arc::new),
        unchecked: Vec::new(),
    };
    assert_eq!(
        gaps_in(&coverage, &root.join(".hidden")),
        [gap(".hidden", OUTSIDE)]
    );
    assert!(gaps_in(&coverage, &root).is_empty());
}

#[cfg(unix)]
#[test]
fn a_folder_discovery_cannot_read_is_a_gap() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    git_init(&root.join("child"));
    let closed = root.join("closed");
    std::fs::create_dir(&closed).unwrap();
    let allow = |mode| {
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o000);
    // The superuser reads it anyway, and then there is no gap to name.
    let readable = std::fs::read_dir(&closed).is_ok();
    let found = discover(&root, DEFAULT_MAX_CHILD_REPOS).unwrap();
    allow(0o700);
    let expected = if readable { vec![] } else { vec![closed] };
    assert_eq!(found.outside, expected);
}
