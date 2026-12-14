use super::*;

fn python_key(root: &Path) -> ServerKey {
    ServerKey {
        kind: ServerKind::Python,
        root: root.to_path_buf(),
    }
}

#[test]
fn restarts_are_limited_per_file_content_and_per_server_window() {
    let root = PathBuf::from("/repo");
    let key = python_key(&root);
    let other_server = ServerKey {
        kind: ServerKind::Custom("basedpyright".into()),
        root: root.clone(),
    };
    let (first, second) = (root.join("first.py"), root.join("second.py"));
    let (old_text, new_text) = (Some([1; 32]), Some([2; 32]));
    let start = Instant::now();
    let at = |minutes: u64| start + Duration::from_secs(minutes * 60);
    let mut restarts = CheckerCrashRestarts::default();

    assert!(restarts.admit(&key, &first, old_text, at(0)));
    // The same text crashing again after its restart is not restarted again.
    assert!(!restarts.admit(&key, &first, old_text, at(30)));
    // Another file of the same server waits for the window to pass.
    assert!(!restarts.admit(&key, &second, old_text, at(9)));
    assert!(restarts.admit(&key, &second, old_text, at(10)));
    // Another server has its own window.
    assert!(restarts.admit(&other_server, &first, old_text, at(10)));
    // Changed text of a restarted file may restart once the window has passed.
    assert!(!restarts.admit(&key, &first, new_text, at(15)));
    assert!(restarts.admit(&key, &first, new_text, at(20)));
}

/// A Python project whose fake server answers pulls slowly, started through
/// the manager as a scoped inspect would start it.
fn running_python_server(root: &Path) -> (LspManager, Config, ServerKey, PathBuf, PathBuf) {
    std::fs::write(
        root.join("pyproject.toml"),
        "[project]\nname = 'crash-restart'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let crashed = root.join("crashed.py");
    let other = root.join("other.py");
    for file in [&crashed, &other] {
        std::fs::write(file, "value = 1\n").unwrap();
    }
    let config = Config {
        project_root: Some(root.to_path_buf()),
        ..Config::default()
    };
    let mut manager = LspManager::new();
    manager.override_binary(
        ServerKind::Python,
        crate::fake_lsp_test_helper::fake_server_binary(),
    );
    manager.set_extra_env("AFT_FAKE_LSP_PULL", "1");
    manager.set_extra_env("AFT_FAKE_LSP_PULL_DELAY_MS", "5000");
    let key = python_key(root);
    // The start runs on a worker thread; it is published by the wait below.
    manager.ensure_server_for_file(&crashed, &config);
    assert!(manager.wait_for_startups(Instant::now() + Duration::from_secs(30)));
    assert!(
        manager.has_client(&key),
        "the fake Python server did not start"
    );
    (manager, config, key, crashed, other)
}

#[test]
fn restart_needs_a_stored_checker_crash() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let (mut manager, config, key, crashed, _) = running_python_server(&root);
    let instance = manager.clients[&key].instance;

    assert!(!manager.restart_after_checker_crash(&key, &crashed, &config));
    assert_eq!(manager.clients[&key].instance, instance);
}

#[test]
fn pull_in_flight_across_a_crash_restart_reports_the_server_starting() {
    let tmp = tempfile::tempdir().unwrap();
    let root = canonicalize_for_lsp(tmp.path()).unwrap();
    let (mut manager, config, key, crashed, other) = running_python_server(&root);
    let old_instance = manager.clients[&key].instance;
    manager
        .open_document_for_servers(&other, std::slice::from_ref(&key))
        .unwrap();
    // Another request's pull is still waiting on the old server.
    let in_flight = manager
        .begin_document_pull(&key, &other, Instant::now() + Duration::from_secs(10))
        .unwrap();
    assert!(matches!(
        in_flight.state,
        DocumentPullState::InFlight { .. }
    ));

    manager.diagnostics.record_failed_check(&key, &crashed);
    assert!(manager.restart_after_checker_crash(&key, &crashed, &config));
    assert!(
        manager.server_is_starting(&key) || manager.has_client(&key),
        "the replacement server must be admitted before the restart returns"
    );

    let outcome = manager.finish_document_pull(in_flight.wait());
    let PullFileOutcome::RequestFailed { reason } = outcome else {
        panic!("a pull on the replaced server cannot report diagnostics: {outcome:?}");
    };
    assert_eq!(reason, RESTARTED_WHILE_PULLING_REASON);
    assert!(reason.contains("server startup is in progress"), "{reason}");

    assert!(manager.wait_for_startups(Instant::now() + Duration::from_secs(30)));
    assert_ne!(manager.clients[&key].instance, old_instance);
    // The same text crashing on the new server is reported, not restarted.
    manager.diagnostics.record_failed_check(&key, &crashed);
    assert_eq!(
        manager.checker_crash_reason(&key, &crashed),
        CHECKER_CRASHED_AFTER_RESTART_REASON
    );
    let instance = manager.clients[&key].instance;
    assert!(!manager.restart_after_checker_crash(&key, &crashed, &config));
    assert_eq!(manager.clients[&key].instance, instance);
}
