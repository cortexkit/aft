//! The session root's call graph under the request's read policy.

use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Duration;

use serde_json::{json, Value};

use crate::protocol::{RawRequest, Response};

#[cfg(unix)]
use super::callgraph_side_copies_tests::{callers, settled};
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

/// Every operation's reply, from the fence and from the path without it, for
/// a fixture where the request may read every file.
fn assert_replies_match_unfenced(f: &Fixture, public: &Path, ctx: &crate::context::AppContext) {
    let unfenced = without_read_fence(|| read_deny_queries(ctx, public));
    let fenced = read_deny_queries(ctx, public);
    let mut cases = fenced.into_iter().zip(unfenced).collect::<Vec<_>>();
    // Refusals and other trace outcomes take their own paths through the
    // fence: an unknown target, a missing destination, an unindexed file.
    let trace = |params: Value| {
        super::trace_to_symbol::handle_trace_to_symbol(&request("trace_to_symbol", params), ctx)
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
    let unfenced = without_read_fence(|| trace_to_named(ctx, public, "entry"));
    let fenced = trace_to_named(ctx, public, "entry");
    assert_eq!(
        rendered("trace_to", &fenced),
        rendered("trace_to", &unfenced)
    );
}

#[test]
fn session_callgraph_replies_unchanged_without_denied_files() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let ctx = f.context();
    // Nothing can be refused: replies skip the fence.
    assert_replies_match_unfenced(&f, &public, &ctx);

    // A deny entry naming no file keeps the per-file checks on, and finds
    // nothing to leave out.
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let ctx = f.context();
    ctx.update_config(|config| config.sandbox.read_deny.push(f.main.join("no-such-file")));
    assert_replies_match_unfenced(&f, &public, &ctx);
}

/// Fails if `run` checks `member` against the read policy: a stalled check
/// of that file would be reached.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn checks_member(member: &Path, run: impl FnOnce() -> Response) -> (bool, Response) {
    use crate::bounded_io::{stall_running_helper, with_budget, Budget};
    let stall = stall_running_helper(member);
    let budget = Budget::after(Duration::from_secs(10))
        .with_path_access_budget(member, Duration::from_secs(1));
    let response = with_budget(Some(budget), run);
    let reached = stall.reached.try_recv().is_ok();
    (reached, response)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn session_callgraph_warm_answers_read_no_static_member() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let note = f.main.join("README.md");
    std::fs::write(&note, "a member no reply shows\n").unwrap();
    let ctx = f.context();
    let ask = || callers(&ctx, &public);
    let first = settled(ask);

    let (checked, warm) = checks_member(&note, ask);
    assert!(!checked, "a warm answer read a static member");
    assert_eq!(rendered("callers", &warm), rendered("callers", &first));
    // A policy change settles the verdicts again from the paths alone.
    ctx.update_config(|config| config.sandbox.read_deny.push(f.main.join("no-such-file")));
    let (checked, _) = checks_member(&note, ask);
    assert!(!checked, "a policy change read a static member");
}

#[cfg(unix)]
#[test]
fn session_callgraph_checks_files_when_a_member_is_a_symbolic_link() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let outside = f.main.with_file_name("outside.rs");
    std::fs::write(&outside, "pub fn elsewhere() {}\n").unwrap();
    std::os::unix::fs::symlink(&outside, f.main.join("src/linked.rs")).unwrap();
    let ctx = f.context();
    // No rule names a file inside the checkout, but the link resolves to a
    // denied file outside it, so members are checked one by one.
    ctx.update_config(|config| config.sandbox.read_deny.push(outside.clone()));
    let reply = settled(|| callers(&ctx, &public));
    assert_eq!(reply.data["skipped_denied"], 1, "{reply:?}");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn session_callgraph_rechecks_only_changed_members_after_an_edit() {
    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.main);
    let note = f.main.join("README.md");
    std::fs::write(&note, "a member no reply shows\n").unwrap();
    let secret = f.main.join("secret");
    std::fs::create_dir(&secret).unwrap();
    let ctx = f.context();
    ctx.update_config(|config| {
        config.sandbox.read_deny.push(private.clone());
        config.sandbox.read_deny.push(secret.clone());
    });
    let first = settled(|| callers(&ctx, &public));
    assert_eq!(first.data["skipped_denied"], 1, "{first:?}");

    let added = secret.join("added.md");
    std::fs::write(&added, "denied\n").unwrap();
    ctx.data_note_paths(std::slice::from_ref(&added));
    let (checked, after) = checks_member(&note, || settled(|| callers(&ctx, &public)));
    assert!(!checked, "an unchanged member was checked again");
    assert_eq!(after.data["skipped_denied"], 2, "{after:?}");
    assert_eq!(after.data["complete"], false, "{after:?}");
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

#[cfg(windows)]
#[test]
fn session_callgraph_reports_allowed_missing_destination_under_verbatim_root() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let ctx = f.context();
    let verbatim_root = std::fs::canonicalize(&f.main).unwrap();
    assert_ne!(verbatim_root, f.main, "exercise two Windows spellings");
    ctx.update_config(|config| config.project_root = Some(verbatim_root));
    let missing = f.main.join("src").join("absent.rs");
    assert!(!missing.exists());
    let reply = super::trace_to_symbol::handle_trace_to_symbol(
        &request(
            "trace_to_symbol",
            json!({"file": public, "symbol": "entry", "toSymbol": "goal", "toFile": missing}),
        ),
        &ctx,
    );
    assert_eq!(reply.data["code"], "to_file_not_found", "{reply:?}");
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

/// Edge cases with nothing denied answer as the session did before the
/// fence: a nested package whose manifest is not UTF-8 still owns its
/// `fn main`, so an enclosing manifest naming that file as a binary does not
/// make it a program root; and members checked live (a link, a file with a
/// second name) change nothing when they are readable.
#[test]
fn session_callgraph_edge_cases_match_the_unfenced_answer() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let nested = f.main.join("nested");
    std::fs::create_dir_all(nested.join("src")).unwrap();
    std::fs::write(nested.join("Cargo.toml"), b"[package]\nname = \"n\xff\"\n").unwrap();
    let nested_main = nested.join("src/main.rs");
    std::fs::write(&nested_main, "fn main() { helper(); }\nfn helper() {}\n").unwrap();
    std::fs::write(
        f.main.join("Cargo.toml"),
        "[package]\nname = \"demo\"\n\n[[bin]]\nname = \"nested\"\npath = \"nested/src/main.rs\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        let outside = f.main.with_file_name("readable");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("target.rs"), "pub fn elsewhere() {}\n").unwrap();
        std::os::unix::fs::symlink(outside.join("target.rs"), f.main.join("src/linked.rs"))
            .unwrap();
        std::fs::hard_link(&public, outside.join("public-second-name.rs")).unwrap();
    }
    let ctx = f.context();

    let unfenced = without_read_fence(|| trace_to_named(&ctx, &nested_main, "helper"));
    let fenced = trace_to_named(&ctx, &nested_main, "helper");
    assert_eq!(
        fenced.data["paths"][0]["root"], "no_caller_found",
        "{fenced:?}"
    );
    assert_eq!(
        rendered("trace_to", &fenced),
        rendered("trace_to", &unfenced)
    );
    assert_replies_match_unfenced(&f, &public, &ctx);
}

/// How long this repository's session graph takes to build and answer its
/// first `callers` call with the read fence switched off, to tell the
/// build's own time from the fence's. Run explicitly:
/// `cargo test --profile ci-storm -p aft-tools --lib -- --ignored --nocapture
/// session_callgraph_cold_build_without_fence`.
#[test]
#[ignore = "latency measurement over the whole repository; run explicitly"]
fn session_callgraph_cold_build_without_fence() {
    let root = crate::path_identity::canonicalize_normalized(
        &crate::test_support::manifest_dir().join("../.."),
    );
    let storage = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(root.clone()),
        storage_dir: Some(storage.path().to_path_buf()),
        ..crate::config::Config::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    ctx.set_canonical_cache_root(root.clone());
    let target = root.join("crates/aft-engine/src/context.rs");
    let ask = || {
        super::callers::handle_callers(
            &request(
                "callers",
                json!({"file": target, "symbol": "validate_search_path"}),
            ),
            &ctx,
        )
    };
    let started = std::time::Instant::now();
    without_read_fence(|| {
        while ask().data["code"] == "callgraph_building" {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    eprintln!("COLD without fence: {:?}", started.elapsed());
    let fenced = std::time::Instant::now();
    ask();
    eprintln!("COLD first fenced answer after: {:?}", fenced.elapsed());
}
