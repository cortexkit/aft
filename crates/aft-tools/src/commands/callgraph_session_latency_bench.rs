//! Latency of the session's own call graph on this repository.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aft_engine::test_bridge::display_data::AppContextTestExt as _;
use serde_json::{json, Value};

use crate::config::Config;
use crate::path_identity::canonicalize_normalized;
use crate::protocol::RawRequest;

fn request(op: &str, params: Value) -> RawRequest {
    RawRequest {
        id: "session-callgraph-latency".into(),
        command: op.into(),
        session_id: Some("session-callgraph-latency".into()),
        lsp_hints: None,
        params,
    }
}

/// Puts the edited file back however the measurement ends.
struct Restore(PathBuf, Vec<u8>);

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, &self.1);
    }
}

fn summary(samples: &mut [Duration]) -> String {
    samples.sort();
    format!(
        "min {:?}, median {:?}, p90 {:?}",
        samples[0],
        samples[samples.len() / 2],
        samples[samples.len() * 9 / 10]
    )
}

/// Warm latency of `callers`, `trace_to_symbol`, `trace_data` and
/// `call_tree` on this repository's own
/// call graph, and the time from an edit to the next answer, without and then
/// with one denied caller file. The file stays self-contained so the same
/// measurement can run against an older tree. Run explicitly:
/// `cargo test --profile ci-storm -p aft-tools --lib -- --ignored --nocapture
/// session_callgraph_warm_latency`.
///
/// The cold-build time it prints is not a production time: this test binary
/// routes every allocation through `aft_base::test_allocations::CountingAllocator`,
/// which uses the system allocator and updates shared counters on each call.
/// The `aft` binary uses `aft_base::alloc_trace::TracingAllocator` instead.
/// Compare cold builds after swapping `TEST_ALLOCATOR` in this crate's
/// `lib.rs` for that allocator.
#[test]
#[ignore = "latency measurement over the whole repository; run explicitly"]
fn session_callgraph_warm_latency() {
    // With `RUST_LOG` set (for example `aft=info`), print the index's own
    // build log alongside the measurement.
    if std::env::var_os("RUST_LOG").is_some() {
        aft_base::logging::capture_log_lines(|| ());
    }
    // `AFT_BENCH_ROOT` measures another tree with this build, to tell a
    // change in the code from a change in the files it indexes.
    let root = canonicalize_normalized(&std::env::var_os("AFT_BENCH_ROOT").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
        PathBuf::from,
    ));
    // Keep the index store outside the checkout, as a real session does: a
    // store inside it is a protected folder of the checkout.
    let storage = tempfile::tempdir().unwrap();
    let config = Config {
        project_root: Some(root.clone()),
        storage_dir: Some(storage.path().to_path_buf()),
        ..Config::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    ctx.set_canonical_cache_root(root.clone());

    let target = root.join("crates/aft-engine/src/context.rs");
    let source = root.join("crates/aft-tools/src/commands/callers.rs");
    let scope = root.join("crates/aft-tools/src/commands/data_callgraph/scope.rs");
    let ask = |op: &str, params: Value| {
        let request = request(op, params);
        match op {
            "callers" => super::callers::handle_callers(&request, &ctx),
            "trace_data" => super::trace_data::handle_trace_data(&request, &ctx),
            "call_tree" => super::call_tree::handle_call_tree(&request, &ctx),
            _ => super::trace_to_symbol::handle_trace_to_symbol(&request, &ctx),
        }
    };
    let queries = [
        (
            "callers (no callers)",
            "callers",
            json!({"file": target, "symbol": "validate_search_path"}),
        ),
        (
            "callers (with callers)",
            "callers",
            json!({"file": scope, "symbol": "read_for_search"}),
        ),
        (
            "trace_to_symbol",
            "trace_to_symbol",
            json!({"file": source, "symbol": "handle_callers",
                   "toSymbol": "validate_search_path", "toFile": target}),
        ),
        (
            "trace_data",
            "trace_data",
            json!({"file": source, "symbol": "handle_callers", "expression": "req"}),
        ),
        (
            "call_tree",
            "call_tree",
            json!({"file": source, "symbol": "handle_callers"}),
        ),
    ];
    let settled = |op: &str, params: &Value| {
        let started = Instant::now();
        let mut calls = 0;
        let mut in_calls = Duration::ZERO;
        loop {
            let call = Instant::now();
            let response = ask(op, params.clone());
            calls += 1;
            in_calls += call.elapsed();
            if response.data["code"] != "callgraph_building" {
                assert!(response.success, "{response:?}");
                return (response, call.elapsed(), calls, in_calls);
            }
            assert!(started.elapsed() < Duration::from_secs(1800), "never built");
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    let started = Instant::now();
    let (_, answer, calls, in_calls) = settled(queries[0].1, &queries[0].2);
    eprintln!(
        "cold build and first answer: {:?} (the answering call: {answer:?}; {calls} calls \
         spent {in_calls:?})",
        started.elapsed()
    );

    let denied = root.join("crates/aft-tools/src/commands/glob.rs");
    let edited = root.join("crates/aft-tools/src/commands/trace_data.rs");
    let original = std::fs::read(&edited).unwrap();
    let _restore = Restore(edited.clone(), original.clone());
    for mode in ["no denied file", "one denied file"] {
        if mode == "one denied file" {
            ctx.update_config(|config| config.sandbox.read_deny.push(denied.clone()));
        }
        for (label, op, params) in &queries {
            let first = Instant::now();
            let reply = ask(op, params.clone());
            let first = first.elapsed();
            assert!(reply.success, "{label}: {reply:?}");
            for _ in 0..10 {
                ask(op, params.clone());
            }
            let mut samples = (0..200)
                .map(|_| {
                    let started = Instant::now();
                    std::hint::black_box(ask(op, params.clone()));
                    started.elapsed()
                })
                .collect::<Vec<_>>();
            eprintln!(
                "LATENCY {mode} | {label}: first {first:?}, {} \
                 (complete={}, skipped_denied={}, total_callers={})",
                summary(&mut samples),
                reply.data["complete"],
                reply.data["skipped_denied"],
                reply.data["total_callers"],
            );
        }
        // From an edit's report to the next answer, which includes waiting for
        // the edit to be applied to the graph.
        let mut samples = (0..10)
            .map(|edit| {
                let mut text = original.clone();
                text.extend_from_slice(format!("// latency edit {mode} {edit}\n").as_bytes());
                std::fs::write(&edited, text).unwrap();
                ctx.data_note_paths(std::slice::from_ref(&edited));
                let started = Instant::now();
                settled(queries[1].1, &queries[1].2);
                started.elapsed()
            })
            .collect::<Vec<_>>();
        eprintln!(
            "LATENCY {mode} | edit to next callers answer: {}",
            summary(&mut samples)
        );
    }
}
