//! A parent folder's search on a computer that cannot search by meaning.

use super::*;
use aft_engine::test_bridge::search_misc::synapse_embed::route_tests::{Computer, Daemon};

#[test]
fn a_parent_folders_search_says_once_that_search_by_meaning_is_off() {
    let temp = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(temp.path()).unwrap();
    let root = base.join("projects");
    let storage = base.join("storage");
    std::fs::create_dir_all(&storage).unwrap();
    init_repo(&root.join("alpha"), "alpha");
    let daemon = Daemon::with_computer(Arc::new(std::sync::Mutex::new(Computer::without_models(
        Some(&["not_installed"]),
    ))));
    let parent = {
        let _git = crate::test_env::hermetic_git_env_guard();
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(storage.clone()),
                ..crate::config::Config::default()
            },
        ));
        let doc = json!({
            "indexes": {"trigram": true, "semantic": true, "callgraph": false},
            "semantic": {"backend": "synapse"},
            "subc": {"connection_file": daemon.path},
        });
        let response = crate::commands::configure::handle_configure(
            &request(json!({
                "id": "configure",
                "command": "configure",
                "harness": "opencode",
                "project_root": root,
                "storage_dir": storage,
                "config": [{"tier": "user", "source": "/u/aft.jsonc", "doc": doc.to_string()}],
            })),
            &ctx,
        );
        assert!(response.success, "configure failed: {response:?}");
        crate::runtime_drain::drain_deferred_configure_maintenance(&ctx);
        ctx
    };
    parent_session(&parent);

    let line = crate::data_layer::status::MeaningOff::NoModel.search_line();
    let ask = |session: &str| {
        routed(
            &parent,
            &request(json!({
                "id": "parent-off",
                "command": "semantic_search",
                "session_id": session,
                "query": "where does the helper give back one",
            })),
        )
        .data
    };
    // Each child publishes its text index on first use.
    let mut asked = 0;
    let first = loop {
        asked += 1;
        assert!(asked < 1_000, "the child never answered");
        let reply = ask(&format!("ses-parent-off-{asked}"));
        if reply["semantic_status"] == "off" && child_gaps(&reply).is_empty() {
            break reply;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = first["text"].as_str().unwrap();
    assert!(
        text.ends_with(&format!("\n{line}\n[semantic: off]")),
        "{text}"
    );
    assert!(!text.contains("not covered by this answer"), "{text}");
    let later = ask(&format!("ses-parent-off-{asked}"));
    let text = later["text"].as_str().unwrap();
    assert!(text.ends_with("\n[semantic: off]"), "{text}");
    assert!(!text.contains("by meaning"), "{text}");
}
