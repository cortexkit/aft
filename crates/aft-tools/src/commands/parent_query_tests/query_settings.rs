//! A parent folder's search follows the settings of a query that apply without
//! a new session.

use super::*;
use crate::config::{SemanticBackend, SemanticBackendConfig};
use crate::config_live::{reload_config_now, ReloadOutcome};
use aft_engine::test_bridge::display_data::meaning_query::{serve, Gate};
use aft_engine::test_bridge::display_data::test_config_file;

/// The embedding server holds every question with these words.
const HELD: &str = "held question";
/// The shortest time limit AFT accepts for a query.
const SHORT_LIMIT_MS: u64 = 500;
const ANSWER_DELAY: Duration = Duration::from_millis(3 * SHORT_LIMIT_MS);
const INSTRUCTION: &str = "Find matching code.";

/// Runs `ask`, whose first held request is answered after [`ANSWER_DELAY`].
fn answered_late<T>(gate: &Gate, ask: impl FnOnce() -> T) -> T {
    gate.close();
    let held = gate.held();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while gate.held() == held && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(ANSWER_DELAY);
            gate.open();
        });
        ask()
    })
}

#[test]
fn a_parent_folders_search_uses_a_changed_time_limit_and_instruction() {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let root = base.join("projects");
    let storage = base.join("storage");
    std::fs::create_dir_all(&storage).unwrap();
    init_repo(&root.join("alpha"), "alpha");
    let (base_url, gate) = serve(HELD);
    // A parent folder only reads vectors, so another session stored them.
    {
        let _git = crate::test_env::hermetic_git_env_guard();
        let semantic = SemanticBackendConfig {
            backend: SemanticBackend::OpenAiCompatible,
            model: "test-hashed".to_string(),
            base_url: Some(base_url.clone()),
            timeout_ms: 120_000,
            ..SemanticBackendConfig::default()
        };
        crate::data_layer::surfaces::fill_root(
            &root.join("alpha"),
            &storage,
            &semantic,
            Arc::new(Default::default),
        )
        .expect("alpha's fill");
    }

    let user_path = base.join("xdg/cortexkit/aft.jsonc");
    let save_settings = |query_timeout_ms: u64, query_instruction: &str| {
        let doc = json!({
            "indexes": {"trigram": true, "semantic": true, "callgraph": false},
            "semantic": {
                "backend": "openai_compatible",
                "model": "test-hashed",
                "base_url": base_url,
                "timeout_ms": 120_000,
                "query_timeout_ms": query_timeout_ms,
                "query_instruction": query_instruction,
            },
        });
        test_config_file::write(&user_path, &doc.to_string());
    };
    save_settings(SHORT_LIMIT_MS, "off");
    let parent = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            storage_dir: Some(storage.clone()),
            ..crate::config::Config::default()
        },
    ));
    {
        let _git = crate::test_env::hermetic_git_env_guard();
        let response = crate::commands::configure::handle_configure(
            &request(json!({
                "id": "configure",
                "command": "configure",
                "harness": "opencode",
                "project_root": root,
                "storage_dir": storage,
                "cortexkit_user_config_path": user_path,
            })),
            &parent,
        );
        assert!(response.success, "configure failed: {response:?}");
    }
    parent_session(&parent);
    let ask = |query: &str| search(&parent, json!({"query": query}));
    settled(
        || ask("where does the helper give back one"),
        |reply| reply.data["semantic_status"] == "ready",
    );

    save_settings(30_000, INSTRUCTION);
    let outcome = reload_config_now(&parent);
    assert!(
        matches!(&outcome, ReloadOutcome::Reloaded { applied, .. }
            if applied.contains(&"semantic.query_timeout_ms")
                && applied.contains(&"semantic.query_instruction")),
        "{outcome:?}"
    );
    let sent = |query: &str| {
        let mut texts = gate.texts_sent();
        texts.retain(|text| text.contains(query));
        texts
    };
    let instructed = |query: &str| format!("Instruct: {INSTRUCTION}\nQuery: {query}");

    // The folder's own request waits for the late answer.
    let query = "where is the held question answered";
    let reply = answered_late(&gate, || ask(query));
    assert_eq!(reply.data["semantic_status"], "ready", "{reply:?}");
    assert_eq!(sent(query), [instructed(query)]);

    // When that request fails at once, the repository asks again, and this
    // second request waits as long.
    let query = "who asks the held question again";
    gate.fail_next(|| {});
    let reply = answered_late(&gate, || ask(query));
    assert_eq!(reply.data["semantic_status"], "ready", "{reply:?}");
    assert_eq!(sent(query), [instructed(query), instructed(query)]);
}
