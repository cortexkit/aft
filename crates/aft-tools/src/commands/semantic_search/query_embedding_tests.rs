use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use aft_engine::test_bridge::display_data::test_config_file::write;
use serde_json::{json, Value};

use super::{embed_query_for_dimension, QueryProducer};
use crate::config::Config;
use crate::config_live::{self, ConfigSources, ReloadOutcome, TierSource};
use crate::config_resolve::{resolve_config, ConfigTier};
use crate::protocol::RawRequest;

#[test]
fn standalone_query_uses_new_env_key_after_live_reload() {
    const OLD_VAR: &str = "AFT_QUERY_LIVE_RELOAD_OLD_KEY";
    const NEW_VAR: &str = "AFT_QUERY_LIVE_RELOAD_NEW_KEY";
    let _lock = aft_base::test_env::process_env_lock();
    let _old = TestEnv::set(OLD_VAR, "fixture-old");
    let _new = TestEnv::set(NEW_VAR, "fixture-new");

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let provider = std::thread::spawn(move || {
        ["Bearer fixture-old", "Bearer fixture-new"]
            .map(|expected| serve_embedding(&listener, Some(expected)).0)
    });
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    std::fs::create_dir(&root).unwrap();
    let user_path = temp.path().join("aft.jsonc");
    let settings = |name| {
        json!({"semantic": {
            "backend": "openai_compatible",
            "base_url": format!("http://{address}/v1"),
            "model": "test-embedding",
            "api_key": format!("{{env:{name}}}"),
            "query_timeout_ms": 10_000,
        }})
        .to_string()
    };
    let user_doc = settings(OLD_VAR);
    std::fs::write(&user_path, &user_doc).unwrap();
    let initial = resolve_config(&[ConfigTier {
        tier: "user".into(),
        source: user_path.to_string_lossy().into_owned(),
        doc: user_doc.clone(),
    }]);
    assert!(initial.errors.is_empty(), "{:?}", initial.errors);
    let mut config = initial.config;
    config.project_root = Some(root);
    config.storage_dir = Some(temp.path().join("storage"));
    let ctx = crate::test_context(Box::new(crate::language::StubProvider), config.clone());
    config_live::stage_configure_sources(ConfigSources {
        personal_project: false,
        prepared_bind_snapshot_id: None,
        approved_user: None,
        user: TierSource {
            tier: "user",
            path: Some(user_path.clone()),
            text: Some(user_doc),
            from_file: true,
        },
        project: TierSource {
            tier: "project",
            path: None,
            text: None,
            from_file: false,
        },
        connected: config,
        owns_user_watch: false,
    });
    config_live::finish_configure(&ctx, true);

    let search_embedding =
        |text| embed_query_for_dimension(text, &ctx, Some(2), QueryProducer::default());
    assert_eq!(search_embedding("before reload").unwrap(), [1.0, 0.0]);

    std::fs::write(&user_path, settings(NEW_VAR)).unwrap();
    let outcome = config_live::reload_config_now(&ctx);
    assert!(
        matches!(&outcome, ReloadOutcome::Reloaded { applied, .. } if applied.contains(&"semantic.api_key")),
        "{outcome:?}"
    );
    let after_reload = search_embedding("after reload");
    assert_eq!(
        provider.join().unwrap(),
        [true, true],
        "embedding provider did not receive the expected authorization after reload"
    );
    assert_eq!(after_reload.unwrap(), [1.0, 0.0]);
    assert_eq!(search_embedding("after reload").unwrap(), [1.0, 0.0]);
}

#[test]
fn query_uses_current_instruction_after_reload_and_reconfigure() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let address = listener.local_addr().unwrap();
    let provider = std::thread::spawn(move || {
        [(); 3].map(|()| {
            let (authorized, input) = serve_embedding(&listener, None);
            assert!(authorized);
            input
        })
    });
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    std::fs::create_dir(&root).unwrap();
    let user_path = temp.path().join("xdg/cortexkit/aft.jsonc");
    let settings = |instruction| {
        write(
            &user_path,
            &json!({
                "indexes": {"trigram": false, "semantic": false, "callgraph": false},
                "semantic": {
                    "backend": "openai_compatible",
                    "base_url": format!("http://{address}/v1"),
                    "model": "qwen3-embedding-fixture",
                    "query_instruction": instruction,
                    "query_timeout_ms": 10_000,
                },
            })
            .to_string(),
        );
    };
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config {
            storage_dir: Some(temp.path().join("storage")),
            ..Config::default()
        },
    );
    let configure = || {
        let req: RawRequest = serde_json::from_value(json!({
            "id": "configure-query-instruction",
            "command": "configure",
            "project_root": root,
            "harness": "opencode",
            "cortexkit_user_config_path": user_path,
        }))
        .unwrap();
        let _git_env = crate::test_env::hermetic_git_env_guard();
        let response = crate::commands::configure::handle_configure(&req, &ctx);
        assert!(response.success, "configure failed: {:?}", response.data);
    };
    let search = || {
        let vector =
            embed_query_for_dimension("cache probe", &ctx, Some(2), QueryProducer::default())
                .unwrap();
        assert_eq!(vector, [1.0, 0.0]);
        ctx.semantic_embedding_model()
            .lock()
            .as_ref()
            .unwrap()
            .query_embedding_cache_stats()
    };

    settings("auto");
    configure();
    assert_eq!(search(), (0, 1, 1));

    settings("off");
    let outcome = config_live::reload_config_now(&ctx);
    assert!(
        matches!(&outcome, ReloadOutcome::Reloaded { applied, .. } if applied.contains(&"semantic.query_instruction")),
        "{outcome:?}"
    );
    assert_eq!(search(), (0, 2, 2), "reload must not reuse the old text");

    settings("Find matching code.");
    configure();
    assert_eq!(search(), (0, 3, 3), "configure must keep the warm cache");
    assert_eq!(search(), (1, 3, 3));

    assert_eq!(
        provider.join().unwrap(),
        [
            json!(["Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery: cache probe"]),
            json!(["cache probe"]),
            json!(["Instruct: Find matching code.\nQuery: cache probe"]),
        ]
    );
}

fn serve_embedding(listener: &TcpListener, expected: Option<&str>) -> (bool, Value) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "embedding request never arrived");
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("provider accept failed: {error}"),
        }
    };
    // Accepted sockets can inherit the listener's nonblocking mode on Windows.
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut reader = BufReader::new(&stream);
    let mut authorization = None;
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.trim().to_owned());
            } else if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
    }
    let mut request = vec![0; length];
    reader.read_exact(&mut request).unwrap();
    let input = serde_json::from_slice::<Value>(&request).unwrap()["input"].clone();
    let authorized = authorization.as_deref() == expected;
    let (status, body) = if authorized {
        ("200 OK", r#"{"data":[{"embedding":[1.0,0.0]}]}"#)
    } else {
        ("401 Unauthorized", "{}")
    };
    write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    (authorized, input)
}

struct TestEnv(&'static str, Option<std::ffi::OsString>);

impl TestEnv {
    fn set(name: &'static str, value: &str) -> Self {
        let previous = std::env::var_os(name);
        std::env::set_var(name, value);
        Self(name, previous)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        match self.1.take() {
            Some(previous) => std::env::set_var(self.0, previous),
            None => std::env::remove_var(self.0),
        }
    }
}
