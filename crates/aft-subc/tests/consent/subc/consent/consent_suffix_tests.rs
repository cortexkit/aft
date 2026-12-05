use super::*;

pub(super) fn suffix_fixture() -> Fixture {
    fixture_with_worker_directory(
        FakeCingulate::up(),
        tempfile::tempdir().unwrap(),
        Arc::new(Executor::new()),
        "broca-call-yield",
    )
}

pub(super) fn worker_suffix_file(f: &Fixture, relative: &str) -> PathBuf {
    let path: PathBuf = f.worker.project_root.join(relative).components().collect();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "pub fn suffix_marker() {}\n").unwrap();
    aft_engine::path_identity::canonicalize_normalized(&path)
}

pub(super) fn build_suffix_inventory(f: &Fixture) {
    let root = aft_engine::path_identity::canonicalize_normalized(&f.worker.project_root);
    let checkout = aft_engine::data_layer::runtime::DataCheckout::open_planes(
        &root,
        &f.dir.path().join("suffix-index"),
        None,
        aft_tools::data_layer::checkout::Planes::ALL,
    )
    .unwrap();
    assert!(matches!(
        checkout.fresh_view(Duration::from_secs(120)),
        aft_engine::data_layer::runtime::Fresh::Ready(_)
    ));
    f.ctx.pin_data_checkout(checkout);
    assert!(matches!(
        f.ctx.text_view(),
        aft_tools::data_layer::host::TextView::Ready(_)
    ));
}

#[tokio::test]
async fn consent_worker_read_suggests_unique_longest_indexed_suffix_without_asking() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = suffix_fixture();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let counterpart = worker_suffix_file(&f, "crates/broca-session-loop/src/run.rs");
    worker_suffix_file(&f, "crates/another-crate/src/run.rs");
    build_suffix_inventory(&f);
    let requested: PathBuf = f
        .dir
        .path()
        .join("broca-session-loop/src/run.rs")
        .components()
        .collect();
    assert!(!requested.exists());

    let reply = f.read(&f.worker, &requested, 7).await;

    assert_eq!(code(&reply), "path_not_found_did_you_mean", "{reply}");
    assert_eq!(
        text(&reply),
        format!(
            "path not found: {}; did you mean {}?",
            requested.display(),
            counterpart.display()
        )
    );
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(f.asks().is_empty());
}

#[tokio::test]
async fn consent_worker_read_ignores_denied_suffix_matches() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = suffix_fixture();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    let counterpart = worker_suffix_file(&f, "crates/broca-session-loop/src/run.rs");
    worker_suffix_file(&f, "guarded-vault/branch/broca-session-loop/src/run.rs");
    build_suffix_inventory(&f);
    let vault = f.worker.project_root.join("guarded-vault");
    f.ctx
        .update_config(|config| config.sandbox.read_deny.push(vault.clone()));

    // Neither a denied match of the same length nor a longer one should
    // hide the only readable suggestion.
    for (id, suffix) in [
        (7, "broca-session-loop/src/run.rs"),
        (8, "branch/broca-session-loop/src/run.rs"),
    ] {
        let requested: PathBuf = f.dir.path().join(suffix).components().collect();
        assert!(!requested.exists());
        let reply = f.read(&f.worker, &requested, id).await;
        assert_eq!(code(&reply), "path_not_found_did_you_mean", "{reply}");
        assert_eq!(
            text(&reply),
            format!(
                "path not found: {}; did you mean {}?",
                requested.display(),
                counterpart.display()
            )
        );
    }
    assert!(f.fake.calls("consent.request").is_empty());
    assert!(f.asks().is_empty());
}

/// A correction names a checkout file only when the request may read it:
/// naming a file in a denied folder would tell whether it exists. A missing
/// spelling gets the same answer whether or not its counterpart exists.
#[tokio::test]
async fn consent_worker_read_does_not_suggest_a_denied_checkout_file() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = suffix_fixture();
    set_hold_budget_for_test(Some(Duration::from_millis(300)));
    worker_suffix_file(&f, "guarded-vault/present.rs");
    build_suffix_inventory(&f);
    let vault = f.worker.project_root.join("guarded-vault");
    f.ctx
        .update_config(|config| config.sandbox.read_deny.push(vault.clone()));
    let requested = |name: &str| -> PathBuf {
        f.dir
            .path()
            .join("guarded-vault")
            .join(name)
            .components()
            .collect()
    };
    let (present, absent) = (requested("present.rs"), requested("absent.rs"));
    assert!(!present.exists() && !absent.exists());

    let present_reply = f.read(&f.worker, &present, 7).await;
    let absent_reply = f.read(&f.worker, &absent, 8).await;

    assert_ne!(
        code(&present_reply),
        "path_not_found_did_you_mean",
        "{present_reply}"
    );
    assert!(
        !text(&present_reply).contains("did you mean"),
        "{present_reply}"
    );
    assert_eq!(
        code(&present_reply),
        code(&absent_reply),
        "{present_reply} / {absent_reply}"
    );
}

#[cfg(test)]
use aft_engine::test_bridge::display_data::IndexHost as _;
