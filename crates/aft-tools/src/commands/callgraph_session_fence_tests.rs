//! The session root's call graph under the request's read policy.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::Config;
use crate::context::AppContext;
use crate::path_identity::canonicalize_normalized;
use crate::protocol::{RawRequest, Response};

use super::callgraph_side_copies_tests::{
    deny_manifest, disable_auto_binaries, read_deny_graph, read_deny_queries, trace_between,
    trace_to_named, Fixture, SOURCE,
};
use super::data_callgraph::without_read_fence;
use aft_engine::test_bridge::display_data::AppContextTestExt as _;

/// A full reply, its notices included, and the agent's text for it.
fn rendered(op: &str, response: &Response) -> (String, String) {
    use crate::subc_format::{format_response_with_context, FormatContext};
    let format = FormatContext {
        callgraph_op: Some(op.into()),
        ..FormatContext::default()
    };
    (
        format!("{response:?}"),
        format_response_with_context("callgraph", response, &format),
    )
}

#[test]
fn session_callgraph_replies_unchanged_without_denied_files() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let ctx = f.context();
    let unfenced = without_read_fence(|| read_deny_queries(&ctx, &public));
    let fenced = read_deny_queries(&ctx, &public);
    let mut cases = fenced.into_iter().zip(unfenced).collect::<Vec<_>>();
    // Refusals and other trace outcomes take their own paths through the
    // fence: an unknown target, a missing destination, an unindexed file.
    let trace = |params: Value| {
        super::trace_to_symbol::handle_trace_to_symbol(&request("trace_to_symbol", params), &ctx)
    };
    let extra = [
        json!({"file": public, "symbol": "entry", "toSymbol": "no_such_symbol"}),
        json!({"file": public, "symbol": "entry", "toSymbol": "visible_caller"}),
        json!({"file": public, "symbol": "entry", "toSymbol": "goal",
               "toFile": "src/missing.rs"}),
        json!({"file": public, "symbol": "entry", "toSymbol": "goal",
               "toFile": "Cargo.toml"}),
    ];
    for params in extra {
        let unfenced = without_read_fence(|| trace(params.clone()));
        cases.push((
            ("trace_to_symbol", trace(params)),
            ("trace_to_symbol", unfenced),
        ));
    }
    for ((op, fenced), (_, unfenced)) in &cases {
        assert!(
            fenced.data.get("skipped_denied").is_none(),
            "{op}: {fenced:?}"
        );
        assert_eq!(rendered(op, fenced), rendered(op, unfenced), "{op}");
    }
    // The same check after an edit: the cached counts belong to the old view.
    std::fs::write(
        f.main.join(SOURCE),
        "mod private;\nmod public;\nfn main() { public::entry(3); }\n",
    )
    .unwrap();
    ctx.data_note_paths(&[f.main.join(SOURCE)]);
    let unfenced = without_read_fence(|| trace_to_named(&ctx, &public, "entry"));
    let fenced = trace_to_named(&ctx, &public, "entry");
    assert_eq!(
        rendered("trace_to", &fenced),
        rendered("trace_to", &unfenced)
    );
}

#[test]
fn session_callgraph_ignores_a_denied_rust_manifest() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let ctx = f.context();
    let manifest = deny_manifest(&ctx, &f.main);

    let before = trace_to_named(&ctx, &public, "visible_caller");
    disable_auto_binaries(&manifest);
    let after = trace_to_named(&ctx, &public, "visible_caller");
    assert!(before.success && after.success, "{before:?} -> {after:?}");
    assert_eq!(before.data["paths"], after.data["paths"]);
    assert_eq!(before.data["paths"][0]["root"], "no_caller_found");
    assert_eq!(before.data["root_counts"], after.data["root_counts"]);
    assert_eq!(before.data["skipped_denied"], 1);
    assert_eq!(after.data["skipped_denied"], 1);
    assert_eq!(after.data["complete"], false);
}

#[test]
fn session_callgraph_checks_destination_policy_before_existence() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let ctx = f.context();
    let denied = f.main.join("src/secret");
    std::fs::create_dir(&denied).unwrap();
    std::fs::write(denied.join("present.rs"), "pub fn goal() {}\n").unwrap();
    ctx.update_config(|config| config.sandbox.read_deny.push(denied));

    let trace = |to_file: &str| {
        super::trace_to_symbol::handle_trace_to_symbol(
            &request(
                "trace_to_symbol",
                json!({"file": public, "symbol": "entry", "toSymbol": "goal",
                       "toFile": to_file}),
            ),
            &ctx,
        )
    };
    for path in ["src/secret/present.rs", "src/secret/absent.rs"] {
        let refused = trace(path);
        assert!(!refused.success, "{refused:?}");
        assert_eq!(refused.data["code"], "denied_floor", "{refused:?}");
    }
    // A missing file the policy allows is still reported as missing.
    let missing = trace("src/absent.rs");
    assert_eq!(missing.data["code"], "to_file_not_found", "{missing:?}");
}

#[test]
fn session_callgraph_denied_count_does_not_reveal_symbol_presence() {
    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.main);
    let ctx = f.context();
    ctx.update_config(|config| config.sandbox.read_deny.push(private));

    let lookup = |guess| {
        let response = trace_between(&ctx, &public, guess);
        assert_eq!(
            response.data["code"], "target_symbol_not_found",
            "{response:?}"
        );
        let mut data = response.data;
        let message = data["message"].as_str().unwrap().replace(guess, "<guess>");
        data["message"] = message.into();
        data
    };
    let hidden = lookup("denied_hop");
    assert_eq!(hidden, lookup("no_such_symbol_xyz"));
    assert_eq!(hidden["complete"], false);
    assert_eq!(hidden["skipped_denied"], 1);
    let text = rendered(
        "trace_to_symbol",
        &trace_between(&ctx, &public, "no_such_symbol_xyz"),
    )
    .1;
    assert!(text.starts_with("Incomplete: skipped 1 file(s)"), "{text}");
}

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
        assert!(started.elapsed() < Duration::from_secs(1800), "never built");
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
