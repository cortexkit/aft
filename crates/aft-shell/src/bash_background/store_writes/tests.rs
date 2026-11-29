use super::*;

#[test]
fn scope_background_tasks_store_ticket_unwind_releases_count_and_keeps_gap() {
    let storage = tempfile::tempdir().unwrap();
    let selected = test_selector("selected");
    let other = test_selector("other");
    let stamp = test_stamp(&selected);
    let (_, lines) = crate::logging::capture_log_lines(|| {
        let result = std::panic::catch_unwind(|| {
            let _ticket = Ticket::new(storage.path(), "unwound", Some(&stamp));
            assert_eq!(outstanding(storage.path()), 1);
            panic!("mirror writer stopped");
        });
        assert!(result.is_err());
    });
    assert_eq!(outstanding(storage.path()), 0);
    assert!(!authoritative(storage.path(), &selected));
    assert!(authoritative(storage.path(), &other));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("task_id=unwound reason=mirror_write_abandoned"));
}

#[test]
fn scope_background_tasks_store_counts_tasks_and_only_a_write_clears_failure() {
    let storage = tempfile::tempdir().unwrap();
    let selected = test_selector("selected");
    let other = test_selector("other");
    let stamp = test_stamp(&selected);
    let scoped_ticket = || Ticket::new(storage.path(), "scoped", Some(&stamp));
    scoped_ticket().failed("initial_failure");
    let first = scoped_ticket();
    let second = scoped_ticket();
    let unknown = Ticket::new(storage.path(), "unscoped", None);
    assert!(!authoritative(storage.path(), &other));
    drop(unknown);
    {
        let state = state(storage.path()).unwrap();
        let mut counts = Counts::default();
        counts.add(&lock(&state));
        assert_eq!(counts.outstanding, 1);
        assert_eq!(counts.failed, 2);
        assert_eq!(counts.failed_unknown_scope, 1);
    }
    assert!(!authoritative(storage.path(), &selected));
    assert!(!authoritative(storage.path(), &other));
    Ticket::new(storage.path(), "unscoped", None).written();
    assert!(authoritative(storage.path(), &other));
    first.superseded();
    second.superseded();
    assert_eq!(outstanding(storage.path()), 0);
    assert!(!authoritative(storage.path(), &selected));
    scoped_ticket().written();
    assert!(authoritative(storage.path(), &selected));
    assert!(lock(&state(storage.path()).unwrap()).tasks.is_empty());
}

#[test]
fn scope_background_tasks_store_failure_limit_is_bounded_and_fails_closed() {
    let storage = tempfile::tempdir().unwrap();
    let selected = test_selector("selected");
    let other = test_selector("other");
    let stamp = test_stamp(&selected);
    for index in 0..FAILED_TASK_LIMIT {
        drop(Ticket::new(
            storage.path(),
            &index.to_string(),
            Some(&stamp),
        ));
    }
    assert!(authoritative(storage.path(), &other));
    let (_, lines) = crate::logging::capture_log_lines(|| {
        for id in ["overflow", "overflow", "next"] {
            Ticket::new(storage.path(), id, Some(&stamp)).failed("overflow_test");
        }
    });
    assert!(!authoritative(storage.path(), &selected));
    assert!(!authoritative(storage.path(), &other));
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("task_id=overflow reason=overflow_test failure_limit_exceeded=true"));
    let state = state(storage.path()).unwrap();
    let store = lock(&state);
    assert_eq!(store.tasks.len(), FAILED_TASK_LIMIT);
    assert_eq!(store.failed, FAILED_TASK_LIMIT);
}
