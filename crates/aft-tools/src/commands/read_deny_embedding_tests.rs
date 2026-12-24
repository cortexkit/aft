//! The text of a file under `sandbox.read_deny` never goes to an embedding
//! service, also when the setting changes while a fill is under way.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::{Config, IndexesConfig, SemanticBackend, SemanticBackendConfig};
use crate::context::AppContext;
use crate::data_layer::meaning_query::{DataMeaning, DataSemantic};
use crate::protocol::RawRequest;
use aft_engine::test_bridge::display_data::meaning_query::{serve, Gate};

/// In the text of the denied file and of no other.
const SECRET: &str = "vaulted_marker";
const DENIED: &str = "src/zz_vault.rs";

struct Fixture {
    ctx: Arc<AppContext>,
    gate: Arc<Gate>,
    root: PathBuf,
    semantic: SemanticBackendConfig,
    storage: tempfile::TempDir,
    _project: tempfile::TempDir,
}

/// A project of `files` plain files and the one to deny, whose requests that
/// name `marker` the embedding server can hold or fail.
fn fixture(files: usize, marker: &'static str, denied: bool) -> Fixture {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(project.path()).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    for index in 0..files {
        std::fs::write(
            root.join(format!("src/f{index:03}.rs")),
            format!("/// Counts the widgets of batch {index}.\npub fn widget_count_{index}(items: &[u32]) -> usize {{\n    items.len() + {index}\n}}\n"),
        )
        .unwrap();
    }
    std::fs::write(
        root.join(DENIED),
        format!("/// Counts the widgets kept apart.\npub fn {SECRET}() -> u32 {{\n    7\n}}\n"),
    )
    .unwrap();
    let (base_url, gate) = serve(marker);
    let semantic = SemanticBackendConfig {
        backend: SemanticBackend::OpenAiCompatible,
        model: "test-hashed".to_string(),
        base_url: Some(base_url),
        timeout_ms: 120_000,
        query_timeout_ms: 30_000,
        ..SemanticBackendConfig::default()
    };
    let mut config = Config {
        project_root: Some(root.clone()),
        storage_dir: Some(storage.path().to_path_buf()),
        indexes: IndexesConfig {
            trigram: true,
            semantic: true,
            callgraph: false,
        },
        semantic: semantic.clone(),
        ..Config::default()
    };
    if denied {
        config.sandbox.read_deny = vec![root.join(DENIED)];
    }
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    ctx.set_canonical_cache_root(root.clone());
    crate::semantic_admission::note_opened("read-deny-embedding-test", &root);
    Fixture {
        ctx: Arc::new(ctx),
        gate,
        root,
        semantic,
        storage,
        _project: project,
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

fn deny(ctx: &AppContext, path: PathBuf) {
    ctx.update_config(|config| config.sandbox.read_deny = vec![path]);
}

impl Fixture {
    fn filled(&self) -> Arc<DataMeaning> {
        wait_for("the fill to finish", || {
            DataSemantic::current(&*self.ctx)
                .and_then(|data| data.serving().cloned())
                .filter(|meaning| meaning.complete())
        })
    }

    fn times_sent(&self, needle: &str) -> usize {
        let sent = self.gate.texts_sent();
        sent.iter().filter(|text| text.contains(needle)).count()
    }

    fn search(&self, id: &str) -> Value {
        let request: RawRequest = serde_json::from_value(json!({
            "id": id,
            "command": "semantic_search",
            "query": "count the widgets kept apart",
            "top_k": 50,
        }))
        .unwrap();
        serde_json::to_value(crate::commands::semantic_search::handle_semantic_search(
            &request, &self.ctx,
        ))
        .unwrap()
    }
}

#[test]
fn a_fill_never_sends_a_denied_file_and_is_complete_without_it() {
    let open = fixture(3, "never-held", false);
    assert_eq!(open.filled().coverage().files, 4);
    assert!(open.times_sent(SECRET) > 0, "the control sends the file");
    let shown = open.search("control");
    assert!(shown.to_string().contains("zz_vault"), "{shown}");

    let denied = fixture(3, "never-held", true);
    let meaning = denied.filled();
    assert_eq!(meaning.snapshot.coverage().files, 3);
    assert!(meaning.snapshot.coverage().pending.is_empty());
    assert!(denied.times_sent("widget_count_0") > 0);
    assert_eq!(denied.times_sent(SECRET), 0);
    let reply = denied.search("denied");
    assert_eq!(reply["success"], true, "{reply}");
    assert!(!reply.to_string().contains("zz_vault"), "{reply}");
    assert_eq!(reply["skipped_denied"], 1, "{reply}");

    // Lifting the setting embeds the file, without a new session.
    denied
        .ctx
        .update_config(|config| config.sandbox.read_deny.clear());
    wait_for("the file to be embedded", || {
        denied.filled();
        (denied.times_sent(SECRET) > 0).then_some(())
    });
}

/// The vectors a file already has stay in the store, and searches leave them
/// out from the next call on.
#[test]
fn a_file_denied_after_it_was_embedded_leaves_the_next_answer() {
    let f = fixture(3, "never-held", false);
    f.filled();
    let sent = f.gate.texts_embedded();
    assert!(f.search("before").to_string().contains("zz_vault"));
    deny(&f.ctx, f.root.join("src/zz_vault.rs"));
    let reply = f.search("after");
    assert_eq!(reply["success"], true, "{reply}");
    assert!(!reply.to_string().contains("zz_vault"), "{reply}");
    assert_eq!(reply["skipped_denied"], 1, "{reply}");
    // One more text: the second search's own question, unless it was kept.
    assert!(f.gate.texts_embedded() <= sent + 2);
}

/// The denied file's text is cut and waits in a later batch of the same round
/// while the service holds the first one.
#[test]
fn a_text_queued_before_the_setting_changed_is_not_sent() {
    let f = fixture(200, "widget_count_0(", false);
    DataSemantic::current(&*f.ctx);
    wait_for("the held first batch", || {
        DataSemantic::current(&*f.ctx);
        (f.gate.held() > 0).then_some(())
    });
    assert_eq!(f.times_sent(SECRET), 0, "the file must be in a later batch");
    deny(&f.ctx, f.root.join(DENIED));
    f.gate.open();
    f.filled();
    assert!(f.times_sent("widget_count_199") > 0);
    assert_eq!(f.times_sent(SECRET), 0);
}

/// The code that sends a request repeats a failed one with the texts it kept
/// from the first try.
#[test]
fn a_repeated_request_leaves_out_a_file_denied_since_the_first_try() {
    let f = fixture(3, SECRET, false);
    f.gate.open();
    let ctx = Arc::clone(&f.ctx);
    let path = f.root.join(DENIED);
    // The first try is sent while the file is still allowed.
    let (counted, first_try) = std::sync::mpsc::channel();
    let gate = Arc::clone(&f.gate);
    f.gate.fail_next(move || {
        deny(&ctx, path);
        counted.send(gate.texts_sent()).unwrap();
    });
    f.filled();
    let first_try = first_try.recv().unwrap();
    let in_first = |needle: &str| {
        first_try
            .iter()
            .filter(|text| text.contains(needle))
            .count()
    };
    assert!(in_first(SECRET) > 0 && in_first("widget_count_0") > 0);
    assert_eq!(f.times_sent(SECRET), in_first(SECRET), "sent again");
    assert!(
        f.times_sent("widget_count_0") > in_first("widget_count_0"),
        "the other files are sent again"
    );
}

/// `aft index` fills without a session.
#[test]
fn a_foreground_fill_never_sends_a_denied_file() {
    let f = fixture(3, "never-held", false);
    let fill = |storage: &Path, denied: Vec<PathBuf>| {
        crate::data_layer::surfaces::fill_root(
            &f.root,
            storage,
            &f.semantic,
            Arc::new(move || (denied.clone(), PathBuf::new())),
        )
        .expect("the fill")
    };
    let other = f.storage.path().join("denied");
    let filled = fill(&other, vec![f.root.join(DENIED)]);
    assert_eq!((filled.files, filled.files_embedded), (3, 3), "{filled:?}");
    assert_eq!(f.times_sent(SECRET), 0);
    let control = fill(&f.storage.path().join("open"), Vec::new());
    assert_eq!(control.files, 4);
    assert!(f.times_sent(SECRET) > 0);
}
