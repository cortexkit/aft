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

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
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
        let deadline = Instant::now() + Duration::from_secs(15);
        while key.cached_failure() != Some(refusal) {
            assert!(Instant::now() < deadline, "vault refusal never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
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
    assert!(prepare(&root, PLANES));
    assert!(activate(&first, &root, storage.path(), &semantic));
    assert!(prepare(&root, PLANES));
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
    assert!(prepare(&root, PLANES));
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
