//! The session root's call graph under the request's read policy.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::Config;
use crate::context::AppContext;
use crate::path_identity::canonicalize_normalized;
use crate::protocol::{RawRequest, Response};

fn request(op: &str, params: Value) -> RawRequest {
    RawRequest {
        id: "session-callgraph-fence".into(),
        command: op.into(),
        session_id: Some("session-callgraph-fence".into()),
        lsp_hints: None,
        params,
    }
}

/// Warm latency of `callers` and `trace_to_symbol` on this repository's own
/// call graph, without and then with one denied caller file. Run explicitly:
/// `cargo test --profile ci-storm -p aft-tools --lib -- --ignored --nocapture
/// session_callgraph_warm_latency`.
#[test]
#[ignore = "latency measurement over the whole repository; run explicitly"]
fn session_callgraph_warm_latency() {
    let root = canonicalize_normalized(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    std::fs::create_dir_all(root.join("target")).unwrap();
    let storage = tempfile::tempdir_in(root.join("target")).unwrap();
    let config = Config {
        project_root: Some(root.clone()),
        storage_dir: Some(storage.path().to_path_buf()),
        ..Config::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    ctx.set_canonical_cache_root(root.clone());

    let target = root.join("crates/aft-engine/src/context.rs");
    let source = root.join("crates/aft-tools/src/commands/callers.rs");
    let callers = || {
        super::callers::handle_callers(
            &request(
                "callers",
                json!({"file": target, "symbol": "validate_search_path"}),
            ),
            &ctx,
        )
    };
    let trace = || {
        super::trace_to_symbol::handle_trace_to_symbol(
            &request(
                "trace_to_symbol",
                json!({"file": source, "symbol": "handle_callers",
                       "toSymbol": "validate_search_path", "toFile": target}),
            ),
            &ctx,
        )
    };

    let started = Instant::now();
    loop {
        let response = callers();
        if response.data["code"] != "callgraph_building" {
            assert!(response.success, "{response:?}");
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(1800),
            "never built"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    eprintln!("cold build and first answer: {:?}", started.elapsed());

    let denied: PathBuf = root.join("crates/aft-tools/src/commands/glob.rs");
    for mode in ["no denied file", "one denied file"] {
        if mode == "one denied file" {
            ctx.update_config(|config| config.sandbox.read_deny.push(denied.clone()));
        }
        for (op, ask) in [
            ("callers", &callers as &dyn Fn() -> Response),
            ("trace_to_symbol", &trace),
        ] {
            let first = Instant::now();
            let reply = ask();
            let first = first.elapsed();
            assert!(reply.success, "{op}: {reply:?}");
            for _ in 0..3 {
                ask();
            }
            let mut samples = (0..30)
                .map(|_| {
                    let started = Instant::now();
                    std::hint::black_box(ask());
                    started.elapsed()
                })
                .collect::<Vec<_>>();
            samples.sort();
            eprintln!(
                "LATENCY {mode} | {op}: first {first:?}, min {:?}, median {:?}, p90 {:?} \
                 (complete={}, skipped_denied={}, total_callers={})",
                samples[0],
                samples[samples.len() / 2],
                samples[samples.len() * 9 / 10],
                reply.data["complete"],
                reply.data["skipped_denied"],
                reply.data["total_callers"],
            );
        }
    }
}
