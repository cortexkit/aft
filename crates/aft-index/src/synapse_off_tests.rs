//! How the client tells a computer that cannot search by meaning from a fault.

use super::route_fixture::{Computer, Daemon, Reply};
use super::*;

/// The error the client fails with on `computer` while AFT's settings name no
/// model.
fn discovery_error(computer: Computer) -> SynapseEmbeddingError {
    let daemon = Daemon::with_computer(Arc::new(Mutex::new(computer)));
    let mut config = daemon.config(0);
    config.model.clear();
    let error = SynapseEmbeddingClient::from_config(&config)
        .err()
        .expect("this computer has no model to discover");
    daemon.finish();
    error
}

#[test]
fn each_reason_for_search_by_meaning_being_off_is_told_apart() {
    for (what, computer, off) in [
        (
            "a model can be downloaded",
            Computer::without_models(Some(&["not_installed"])),
            MeaningOff::NoModel,
        ),
        (
            "no model can run here",
            Computer::without_models(Some(&[])),
            MeaningOff::UnusableGraphics,
        ),
        (
            "an older engine without a catalog",
            Computer::without_models(None),
            MeaningOff::NoModel,
        ),
        (
            "a catalog reply without models",
            Computer {
                catalog: Some(json!({"result": {}})),
                ..Computer::without_models(None)
            },
            MeaningOff::NoModel,
        ),
        (
            "no engine configured",
            Computer::without_engine(),
            MeaningOff::without_engine(std::env::consts::OS, std::env::consts::ARCH),
        ),
    ] {
        assert_eq!(
            discovery_error(computer),
            SynapseEmbeddingError::Off(off),
            "{what}"
        );
    }
}

#[test]
fn an_intel_mac_is_not_told_to_install_an_engine_that_has_no_version_for_it() {
    for (os, arch, off) in [
        ("macos", "x86_64", MeaningOff::UnusableGraphics),
        ("macos", "aarch64", MeaningOff::EngineNotInstalled),
        ("linux", "x86_64", MeaningOff::EngineNotInstalled),
        ("windows", "x86_64", MeaningOff::EngineNotInstalled),
    ] {
        assert_eq!(MeaningOff::without_engine(os, arch), off, "{os} {arch}");
    }
}

#[test]
fn a_downloaded_reranker_is_no_model_for_search_by_meaning() {
    let reranker = pause_test_support::models_list_default_sample("both-tasks-marked")["result"]
        ["models"][0]
        .clone();
    assert_eq!(reranker["default_for_task"], "rerank");
    let mut computer = Computer::without_models(Some(&["not_installed"]));
    computer.models["result"]["models"] = json!([reranker]);
    assert_eq!(
        discovery_error(computer),
        SynapseEmbeddingError::Off(MeaningOff::NoModel)
    );
}

#[test]
fn removing_the_pinned_embedding_model_only_reports_no_model_if_none_remain() {
    let nested = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reply_form = nested.clone();
    let computer = Arc::new(Mutex::new(Computer::with_model()));
    let daemon = Daemon::with_computer(computer.clone());
    let mut config = daemon.config(0);
    config.model.clear();
    let mut client = SynapseEmbeddingClient::from_config(&config).unwrap();
    let pin = client.identity().clone();
    let reranker = pause_test_support::models_list_default_sample("both-tasks-marked")["result"]
        ["models"][0]
        .clone();
    let original = computer.lock().unwrap().clone();
    let mut removed = Computer::without_models(Some(&["not_installed"]));
    removed.models["result"]["models"] = json!([reranker]);
    removed.replies = Some(Arc::new(move |request| {
        (request["method"] == QUERY_OPERATION).then(|| {
            assert_eq!(request["params"]["required_fingerprint"], "pinned");
            assert!(request["params"].get("model").is_none());
            let error = json!({"code":"substitution_rejected", "message":"catalog fingerprints cannot be substituted"});
            if reply_form.load(Ordering::SeqCst) {
                Reply::Response(json!({"result":{"error":error}}))
            } else {
                Reply::Error(error)
            }
        })
    }));
    *computer.lock().unwrap() = removed.clone();

    let query =
        |client: &mut SynapseEmbeddingClient| client.embed_query("words", Duration::from_secs(2));
    let error = query(&mut client).unwrap_err();
    assert_eq!(error, SynapseEmbeddingError::Off(MeaningOff::NoModel));
    assert!(error
        .to_string()
        .contains("ck synapse models download qwen3-embedding-0.6b"));
    assert_eq!(
        SynapseEmbeddingClient::from_config_with_pin(&config, Some(&pin)).err(),
        Some(error)
    );

    nested.store(true, Ordering::SeqCst);
    removed.catalog = original.catalog.clone();
    *computer.lock().unwrap() = removed;
    assert!(matches!(
        query(&mut client),
        Err(SynapseEmbeddingError::FingerprintMismatch { .. })
    ));
    assert_eq!(
        SynapseEmbeddingClient::from_config_with_pin(&config, Some(&pin)).err(),
        Some(SynapseEmbeddingError::PinnedModelUnavailable(
            pin.fingerprint.clone()
        ))
    );

    *computer.lock().unwrap() = original;
    assert_eq!(query(&mut client).unwrap(), [1.0, 0.0]);
    assert_eq!(client.identity(), &pin);
    daemon.finish();
}

#[test]
fn a_configured_model_name_does_not_turn_an_empty_engine_into_a_fault() {
    let daemon = Daemon::with_computer(Arc::new(Mutex::new(Computer::without_models(Some(&[
        "not_installed",
    ])))));
    let config = daemon.config(0);
    assert!(!config.model.is_empty());
    assert_eq!(
        SynapseEmbeddingClient::from_config(&config).err(),
        Some(SynapseEmbeddingError::Off(MeaningOff::NoModel))
    );
    daemon.finish();
}

#[test]
fn an_installed_model_the_engine_does_not_serve_stays_a_fault() {
    let error = discovery_error(Computer::without_models(Some(&["installed"])));
    assert_eq!(error, SynapseEmbeddingError::MissingModel);
    assert_eq!(MeaningOff::from_text(&error.to_string()), None);
}

#[test]
fn an_engine_missing_from_the_catalog_for_a_moment_is_not_called_uninstalled() {
    let error = discovery_error(Computer {
        listed: false,
        ..Computer::with_model()
    });
    assert!(
        matches!(error, SynapseEmbeddingError::CapabilityUnavailable(_)),
        "{error:?}"
    );
    assert_eq!(MeaningOff::from_text(&error.to_string()), None);
}

#[test]
fn an_unreachable_daemon_is_not_one_of_the_reasons() {
    let daemon = Daemon::with_computer(Arc::new(Mutex::new(Computer::without_engine())));
    let mut config = daemon.config(0);
    // The daemon's own file goes with it, so keep a copy that names its port.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("connection.json");
    std::fs::copy(&daemon.path, &path).unwrap();
    config.subc_connection_file = Some(path);
    daemon.finish();
    let error = SynapseEmbeddingClient::from_config(&config).err().unwrap();
    assert!(
        matches!(
            error,
            SynapseEmbeddingError::DaemonUnavailable(_) | SynapseEmbeddingError::Timeout(_)
        ),
        "{error:?}"
    );
    assert_eq!(MeaningOff::from_text(&error.to_string()), None);
}
