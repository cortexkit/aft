//! Replies of a computer that cannot search by meaning, over a fake daemon
//! whose Local AI Engine changes while AFT runs.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::{
    IndexesConfig, RerankBackendKind, RerankConfig, SearchConfig, SemanticBackend,
    SemanticBackendConfig,
};
use crate::context::AppContext;
use crate::data_layer::meaning_query::DataSemantic;
use crate::data_layer::status::{MeaningOff, SemanticIndexStatus};
use aft_engine::test_bridge::search_misc::synapse_embed::route_tests::{Computer, Daemon};

const QUERY: &str = "where the scheduler drains the work queue";

const NO_MODEL: &str = "Search by meaning is off, because this computer has no model for it yet. These results come from text and names. The person can turn it on with `ck synapse models download qwen3-embedding-0.6b` (1.2 GB).";
const NO_GRAPHICS: &str = "Search by meaning is off, because the Local AI Engine can't use this computer's graphics. These results come from text and names.";
const NO_ENGINE: &str = "Search by meaning is off, because the Local AI Engine isn't installed. These results come from text and names. The person can add it with `ck setup synapse`, if this computer has a graphics card that it can use.";

struct Setup {
    _project: tempfile::TempDir,
    _storage: tempfile::TempDir,
    _daemon: Daemon,
    computer: Arc<Mutex<Computer>>,
    ctx: AppContext,
}

impl Setup {
    fn new(computer: Computer) -> Self {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(project.path()).unwrap();
        std::fs::write(
            root.join("queue.rs"),
            "/// The scheduler drains the work queue.\npub fn drain_work_queue() {}\n",
        )
        .unwrap();
        let computer = Arc::new(Mutex::new(computer));
        let daemon = Daemon::with_computer(Arc::clone(&computer));
        let config = crate::config::Config {
            project_root: Some(root.clone()),
            storage_dir: Some(storage.path().to_path_buf()),
            indexes: IndexesConfig {
                trigram: true,
                semantic: true,
                callgraph: false,
            },
            // As under CortexKit, where Synapse also reranks by default.
            search: SearchConfig {
                rerank: Some(RerankConfig {
                    backend: Some(RerankBackendKind::Synapse),
                    ..RerankConfig::default()
                }),
                ..SearchConfig::default()
            },
            semantic: SemanticBackendConfig {
                backend: SemanticBackend::Synapse,
                model: String::new(),
                subc_connection_file: Some(daemon.path.clone()),
                route_project_root: Some(root.clone()),
                timeout_ms: 5_000,
                query_timeout_ms: 5_000,
                query_instruction: "off".into(),
                ..SemanticBackendConfig::default()
            },
            ..crate::config::Config::default()
        };
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.set_canonical_cache_root(root.clone());
        crate::semantic_admission::note_opened("meaning-off-test", &root);
        let setup = Self {
            _project: project,
            _storage: storage,
            _daemon: daemon,
            computer,
            ctx,
        };
        let checkout = setup.ctx.data_checkout().unwrap();
        wait_for("the text index", || checkout.view());
        setup
    }

    fn change(&self, computer: Computer) {
        *self.computer.lock().unwrap() = computer;
    }

    fn wait_until_off(&self, off: MeaningOff) {
        wait_for(
            "search by meaning to be off",
            || match DataSemantic::current(&self.ctx)?.status() {
                SemanticIndexStatus::Off(found) if found == off => Some(()),
                _ => None,
            },
        );
    }

    /// The reply as an agent reads it, and its data.
    fn ask(&self, session: &str, params: Value) -> (String, Value) {
        let mut request = json!({
            "id": "meaning-off",
            "command": "semantic_search",
            "session_id": session,
            "top_k": 5,
        });
        request
            .as_object_mut()
            .unwrap()
            .extend(params.as_object().unwrap().clone());
        let request: crate::protocol::RawRequest = serde_json::from_value(request).unwrap();
        let response = super::super::handle_semantic_search(&request, &self.ctx);
        assert!(response.success, "{response:?}");
        let text = crate::subc_format::format_search_for_test(&response.data);
        (text, response.data)
    }
}

fn wait_for<T>(what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A reply that says nothing about search by meaning but its closing tag.
#[track_caller]
fn assert_only_the_tag(text: &str) {
    assert!(
        text.ends_with("\ntrigram: ready\n[semantic: off]"),
        "{text}"
    );
    assert_eq!(text.matches("semantic").count(), 1, "{text}");
    for word in ["Semantic", "unavailable", "by meaning", "partial", "rerank"] {
        assert!(!text.contains(word), "{word}: {text}");
    }
    assert!(text.contains("queue.rs"), "{text}");
}

#[test]
fn each_reason_is_said_once_and_later_results_only_end_with_the_tag() {
    for (name, computer, off, line) in [
        (
            "no-model",
            Computer::without_models(Some(&["not_installed"])),
            MeaningOff::NoModel,
            NO_MODEL,
        ),
        (
            "no-graphics",
            Computer::without_models(Some(&[])),
            MeaningOff::UnusableGraphics,
            NO_GRAPHICS,
        ),
        (
            "no-engine",
            Computer::without_engine(),
            MeaningOff::EngineNotInstalled,
            NO_ENGINE,
        ),
    ] {
        let setup = Setup::new(computer);
        setup.wait_until_off(off);

        wait_for("the reranker's first build", || {
            use super::super::rerank::{installed_backend, slot::Installed};
            match installed_backend(&setup.ctx) {
                Installed::NotReady(reason) if reason != "backend not ready" => Some(()),
                _ => None,
            }
        });

        let session = format!("ses-off-{name}");
        let (text, data) = setup.ask(&session, json!({"query": QUERY}));
        assert_eq!(text.matches(line).count(), 1, "{text}");
        assert_eq!(data["semantic_notice"], line);
        assert_eq!(data["semantic_status"], "off", "{data}");
        assert_eq!(data["semantic_off"], off.code());
        assert_eq!(data["lanes"]["semantic"]["status"], "off", "{data}");
        assert_eq!(data["warnings"].as_array().map_or(0, Vec::len), 0, "{data}");
        assert_only_the_tag(&text.replace(&format!("{line}\n"), ""));

        for params in [
            json!({"query": QUERY}),
            json!({"query": "drain_work_queue"}),
            json!({"pattern": "drain_work_\\w+"}),
            json!({"query": QUERY, "pattern": "drain_work_\\w+"}),
        ] {
            let (text, data) = setup.ask(&session, params);
            assert_only_the_tag(&text);
            assert!(data.get("semantic_notice").is_none(), "{data}");
        }
        let (text, _) = setup.ask(&format!("{session}-other"), json!({"query": QUERY}));
        assert!(text.contains(line), "another conversation is told: {text}");

        let status = setup.ctx.build_status_snapshot();
        assert_eq!(status["semantic_index"]["status"], "off", "{status}");
        assert_eq!(status["semantic_index"]["reason"], off.reason(), "{status}");
        let health = setup
            .ctx
            .try_health_snapshot(Path::new("/project"))
            .semantic_index
            .unwrap();
        assert_eq!(health.meaning_off_reason(), Some(off));
        assert_eq!(
            crate::data_layer::surfaces::warm_meaning(&setup.ctx),
            Some(crate::data_layer::surfaces::WarmState::Off(off))
        );
    }
}

#[test]
fn a_changed_reason_is_said_once_and_an_arrived_model_is_found() {
    let setup = Setup::new(Computer::without_engine());
    setup.wait_until_off(MeaningOff::EngineNotInstalled);
    let session = "ses-off-changing";
    let (text, _) = setup.ask(session, json!({"query": QUERY}));
    assert!(text.contains(NO_ENGINE), "{text}");

    // The test never asks for a retry: the background fill finds both
    // changes on its own schedule.
    setup.change(Computer::without_models(Some(&["not_installed"])));
    setup.wait_until_off(MeaningOff::NoModel);
    // A search gives the reason that its own question to the engine met. Right
    // after the change that can still be the old one, which was said already.
    wait_for("a search that met the new reason", || {
        let (text, _) = setup.ask(session, json!({"query": QUERY}));
        if text.contains(NO_MODEL) {
            return Some(());
        }
        assert_only_the_tag(&text);
        None
    });
    let (text, _) = setup.ask(session, json!({"query": QUERY}));
    assert_only_the_tag(&text);

    setup.change(Computer::with_model());
    wait_for("the model to be found", || {
        DataSemantic::current(&setup.ctx)?
            .serving()
            .filter(|meaning| meaning.complete())
            .map(|_| ())
    });
    let (text, data) = wait_for("a search that met the model", || {
        let (text, data) = setup.ask(session, json!({"query": QUERY}));
        if text.ends_with("semantic: ready") {
            return Some((text, data));
        }
        assert_only_the_tag(&text);
        None
    });
    // This engine has no reranking model, and that is no fault either.
    assert!(!text.contains("rerank"), "{text}");
    assert_eq!(data["semantic_status"], "ready", "{data}");
    assert_eq!(
        setup.ctx.build_status_snapshot()["semantic_index"]["status"],
        "ready"
    );
}

#[test]
fn an_engine_that_has_a_model_and_fails_stays_a_fault() {
    assert_a_fault(Computer::without_models(Some(&["installed"])));
}

/// The daemon can start before it has every configured module in its catalog.
#[test]
fn an_engine_that_is_gone_for_a_moment_is_not_called_off() {
    assert_a_fault(Computer {
        listed: false,
        ..Computer::with_model()
    });
}

#[track_caller]
fn assert_a_fault(computer: Computer) {
    let setup = Setup::new(computer);
    wait_for("the fault", || {
        matches!(
            DataSemantic::current(&setup.ctx)?.status(),
            SemanticIndexStatus::Failed(_)
        )
        .then_some(())
    });
    let (text, data) = setup.ask("ses-off-fault", json!({"query": QUERY}));
    assert!(text.contains("Semantic search unavailable: "), "{text}");
    assert!(!text.contains("semantic: off"), "{text}");
    assert_eq!(data["semantic_status"], "unavailable", "{data}");
    let health = setup
        .ctx
        .try_health_snapshot(Path::new("/project"))
        .semantic_index
        .unwrap();
    assert_eq!(health.status, "degraded");
}
