//! The session call graph's read fence for members whose identity a path
//! check cannot settle, for auxiliary reads, and for output produced outside
//! the graph filter.

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

use serde_json::json;

#[cfg(unix)]
use super::callgraph_side_copies_tests::trace_to_named;
use super::callgraph_side_copies_tests::{callers, read_deny_graph, settled, Fixture};
use crate::context::AppContext;
use crate::protocol::Response;
#[cfg(unix)]
use aft_engine::test_bridge::display_data::AppContextTestExt as _;

/// A directory beside the fixture's checkouts, outside every project root.
#[cfg(unix)]
fn outside(f: &Fixture, name: &str) -> PathBuf {
    let dir = f.main.with_file_name(name);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn deny(ctx: &AppContext, path: &Path) {
    let path = path.to_path_buf();
    ctx.update_config(|config| config.sandbox.read_deny.push(path));
}

fn names(response: &Response, needle: &str) -> bool {
    response.data.to_string().contains(needle)
}

/// A hard link inside the checkout to a denied file outside it has an
/// allowed name, but reading it opens the denied file. Its member must be
/// checked against the opened file, and its graph facts kept out.
#[cfg(unix)]
#[test]
fn session_callgraph_checks_hard_link_aliases_live() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let secret = outside(&f, "secrets").join("secret.rs");
    std::fs::write(
        &secret,
        "pub fn hidden_alias() -> u32 { crate::public::callee(1) }\n",
    )
    .unwrap();
    std::fs::hard_link(&secret, f.main.join("src/alias.rs")).unwrap();
    let ctx = f.context();
    deny(&ctx, &secret);
    let reply = settled(|| callers(&ctx, &public));
    assert!(reply.success, "{reply:?}");
    assert!(!names(&reply, "hidden_alias"), "{reply:?}");
    assert!(!names(&reply, "alias.rs"), "{reply:?}");
    assert_eq!(reply.data["skipped_denied"], 1, "{reply:?}");
    assert_eq!(reply.data["complete"], false, "{reply:?}");
}

/// A link's verdict follows where it resolves now: retargeting a hop outside
/// the checkout changes the count with no change to any member.
#[cfg(unix)]
#[test]
fn session_callgraph_counts_dynamic_members_live() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let allowed = outside(&f, "allowed");
    let denied = outside(&f, "denied");
    std::fs::write(allowed.join("target.rs"), "pub fn elsewhere() {}\n").unwrap();
    std::fs::write(denied.join("target.rs"), "pub fn elsewhere() {}\n").unwrap();
    let hop = outside(&f, "hops").join("hop");
    std::os::unix::fs::symlink(&allowed, &hop).unwrap();
    std::os::unix::fs::symlink(hop.join("target.rs"), f.main.join("src/linked.rs")).unwrap();
    let ctx = f.context();
    deny(&ctx, &denied);
    let query = || {
        settled(|| {
            super::call_tree::handle_call_tree(
                &super::callgraph_side_copies_tests::request(
                    "call_tree",
                    json!({"file": public, "symbol": "visible_caller"}),
                ),
                &ctx,
            )
        })
    };
    let before = query();
    assert!(before.data.get("skipped_denied").is_none(), "{before:?}");

    std::fs::remove_file(&hop).unwrap();
    std::os::unix::fs::symlink(&denied, &hop).unwrap();
    let after = query();
    assert_eq!(after.data["skipped_denied"], 1, "{after:?}");
    assert_eq!(after.data["complete"], false, "{after:?}");
}

/// A live check that cannot finish neither counts the member as denied nor
/// shows it: the answer is only marked incomplete.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn session_callgraph_stalled_dynamic_member_is_incomplete_without_a_count() {
    use crate::bounded_io::{finish_response, stall_running_helper, with_budget, Budget};
    use std::time::Duration;

    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let target = outside(&f, "allowed").join("target.rs");
    std::fs::write(
        &target,
        "pub fn linked() -> u32 { crate::public::callee(3) }\n",
    )
    .unwrap();
    let link = f.main.join("src/linked.rs");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let ctx = f.context();
    let before = settled(|| callers(&ctx, &public));
    assert!(before.success, "{before:?}");

    let stall = stall_running_helper(&link);
    let budget = Budget::after(Duration::from_secs(10))
        .with_path_access_budget(&link, Duration::from_secs(1));
    let after = with_budget(Some(budget), || finish_response(callers(&ctx, &public)));
    stall
        .reached
        .try_recv()
        .expect("the link's live check reached the stalled lane");
    assert!(after.success, "{after:?}");
    assert_eq!(after.data["complete"], false, "{after:?}");
    assert!(after.data.get("skipped_denied").is_none(), "{after:?}");
    assert!(!names(&after, "linked"), "{after:?}");
}

/// Root classification reads Cargo manifests that need not be members: an
/// ignored manifest that links to a denied file outside the checkout must be
/// treated as absent.
#[cfg(unix)]
#[test]
fn session_callgraph_reads_ignored_manifests_through_the_policy() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let manifest = outside(&f, "manifests").join("Cargo.toml");
    std::fs::write(&manifest, "[package]\nname = \"demo\"\n").unwrap();
    std::fs::remove_file(f.main.join("Cargo.toml")).unwrap();
    std::os::unix::fs::symlink(&manifest, f.main.join("Cargo.toml")).unwrap();
    std::fs::write(f.main.join(".gitignore"), "Cargo.toml\n").unwrap();
    let ctx = f.context();
    deny(&ctx, &manifest);

    let before = trace_to_named(&ctx, &public, "visible_caller");
    std::fs::write(&manifest, "[package]\nname = \"demo\"\nautobins = false\n").unwrap();
    let after = trace_to_named(&ctx, &public, "visible_caller");
    assert!(before.success && after.success, "{before:?} -> {after:?}");
    assert_eq!(before.data["root_counts"], after.data["root_counts"]);
    assert_eq!(
        before.data["paths"][0]["root"], "no_caller_found",
        "{before:?}"
    );
}

/// Edits the watcher has not applied yet are named after the answer is
/// built. A pending edit to a denied file is neither named nor counted.
#[test]
fn session_callgraph_pending_notice_omits_denied_paths() {
    use crate::run_tool_call::{run_tool_call, ToolCallContext, ToolCallOutcome};

    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.main);
    let ctx = f.context();
    deny(&ctx, &private);
    settled(|| callers(&ctx, &public));

    let call = |pending: &[&Path]| {
        let counters = ctx.watcher_counters();
        let pending = pending
            .iter()
            .map(|path| path.to_path_buf())
            .collect::<Vec<_>>();
        aft_engine::test_bridge::search_misc::watcher::note_unflushed_paths(&counters, &pending);
        let args = json!({"op": "callers", "path": public, "symbol": "callee"});
        let format = crate::subc_format::FormatContext::from_tool_call("callgraph", &args, &f.main);
        let tool_ctx = ToolCallContext {
            project_root: f.main.clone(),
            session_id: Some("side-copy-session".into()),
            request_id: "pending-callgraph".into(),
            ..Default::default()
        };
        let dispatch = |req: crate::protocol::RawRequest, ctx: &AppContext| {
            super::callers::handle_callers(&req, ctx)
        };
        let ToolCallOutcome::Unary(result) = run_tool_call(
            "callgraph",
            args,
            &format,
            &tool_ctx,
            &ctx,
            &dispatch,
            None,
            None,
        );
        aft_engine::test_bridge::search_misc::watcher::clear_unflushed_paths(&counters);
        result
    };

    let denied = call(&[&private]);
    assert!(denied.response.success, "{:?}", denied.response);
    assert!(
        !names(&denied.response, "private.rs"),
        "{:?}",
        denied.response
    );
    assert!(!denied.text.contains("private.rs"), "{}", denied.text);
    assert!(!denied.text.contains("1 files"), "{}", denied.text);

    // An allowed pending file is still named, as before.
    let allowed = call(&[&private, &public]);
    assert!(
        names(&allowed.response, "src/public.rs"),
        "{:?}",
        allowed.response
    );
    assert!(
        !names(&allowed.response, "private.rs"),
        "{:?}",
        allowed.response
    );
    assert_eq!(allowed.response.data["complete"], false);

    #[cfg(unix)]
    {
        let secret = f.main.join("src/secret");
        std::fs::create_dir(&secret).unwrap();
        std::os::unix::fs::symlink("..", secret.join("dirlink_pending")).unwrap();
        deny(&ctx, &secret);
        let blocked = call(&[&secret.join("dirlink_pending/public.rs"), &public]);
        assert!(blocked.response.success, "{:?}", blocked.response);
        assert!(
            names(&blocked.response, "src/public.rs"),
            "{:?}",
            blocked.response
        );
        assert!(
            !names(&blocked.response, "dirlink_pending"),
            "{:?}",
            blocked.response
        );
        assert!(
            !blocked.text.contains("dirlink_pending"),
            "{}",
            blocked.text
        );
    }
}

/// A read failure recorded by the shared store can name any member. A
/// request that may not read every member gets the opaque diagnostic; one
/// that may still gets the detail.
#[test]
fn session_callgraph_failure_text_omits_denied_paths() {
    use aft_engine::test_bridge::display_data::data_layer::checkout::inject_read_failures_for_test;

    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.main);
    let ctx = f.context();
    settled(|| callers(&ctx, &public));
    let failure = "src/private.rs: checksum mismatch".to_string();

    let readable = {
        let _failing = inject_read_failures_for_test(vec![failure.clone()]);
        callers(&ctx, &public)
    };
    assert!(!readable.success, "{readable:?}");
    assert!(names(&readable, "src/private.rs"), "{readable:?}");

    deny(&ctx, &private);
    let denied = {
        let _failing = inject_read_failures_for_test(vec![failure]);
        callers(&ctx, &public)
    };
    assert!(!denied.success, "{denied:?}");
    assert_eq!(denied.data["code"], "callgraph_unavailable", "{denied:?}");
    assert!(!names(&denied, "private.rs"), "{denied:?}");
}

#[cfg(unix)]
#[test]
fn session_callgraph_failed_refresh_hides_a_deleted_denied_member() {
    use crate::callgraph_store::CallGraphStoreError;
    use crate::data_layer::checkout::PlaneStatus;

    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.main);
    let ctx = f.context();
    settled(|| callers(&ctx, &public));
    let checkout = ctx.data_checkout().expect("session checkout");
    checkout.set_background_refresh(false);

    let req = super::callgraph_side_copies_tests::request("callers", json!({}));
    let failed = |reason: &str, names_no_member| {
        super::data_callgraph::failed_build(
            &req,
            &ctx,
            "callers",
            CallGraphStoreError::Unavailable(format!("the call graph is unavailable: {reason}")),
            names_no_member,
            checkout.view(),
        )
    };

    // An in-place edit keeps its file's identity; a pending view can still
    // prove the graph's members readable and show the usual diagnostic.
    let mut text = std::fs::read(&public).unwrap();
    text.extend_from_slice(b"\n// An in-place edit.\n");
    std::fs::write(&public, text).unwrap();
    checkout.note_paths(&[public]);
    assert!(matches!(
        checkout.view().unwrap().status().callgraph,
        PlaneStatus::Building { .. }
    ));
    let readable = failed("src/private.rs: no space left", false);
    assert!(names(&readable, "private.rs"), "{readable:?}");
    assert!(readable.data.get("complete").is_none(), "{readable:?}");

    deny(&ctx, &private);
    std::fs::remove_file(&private).unwrap();
    checkout.note_paths(&[private]);
    let view = checkout.view().expect("previous graph publication");
    assert!(matches!(
        view.status().callgraph,
        PlaneStatus::Building { .. }
    ));
    assert!(view.callgraph_has_file("src/private.rs"));
    assert!(view.current_state().get(b"src/private.rs").is_none());

    let response = failed("src/private.rs: no space left", false);
    assert_eq!(response.data["code"], "callgraph_unavailable");
    assert!(!names(&response, "private.rs"), "{response:?}");
    assert_eq!(response.data["complete"], false, "{response:?}");
    let member_free = failed("the index is busy", true);
    assert!(names(&member_free, "the index is busy"), "{member_free:?}");
}

/// A build that failed before any view was published has no members to
/// check its reason against. The reason is shown only when the failure names
/// no file of the checkout; any other failure gets the opaque diagnostic,
/// even when nothing is denied.
#[test]
fn session_callgraph_first_build_failure_shows_only_text_naming_no_file() {
    use crate::callgraph_store::CallGraphStoreError;

    let f = Fixture::new();
    let ctx = f.context();
    let req = super::callgraph_side_copies_tests::request("callers", json!({}));
    let failed = |reason: &str, names_no_member| {
        super::data_callgraph::failed_build(
            &req,
            &ctx,
            "callers",
            CallGraphStoreError::Unavailable(format!("the call graph is unavailable: {reason}")),
            names_no_member,
            None,
        )
    };
    let naming = failed("src/private.rs: no space left", false);
    assert!(!naming.success, "{naming:?}");
    assert_eq!(naming.data["code"], "callgraph_unavailable", "{naming:?}");
    assert!(!names(&naming, "private.rs"), "{naming:?}");

    deny(&ctx, &f.main.join("src/private.rs"));
    let busy = "Another build is writing this repository's index; try again shortly.";
    let shown = failed(busy, true);
    assert!(!shown.success, "{shown:?}");
    assert!(names(&shown, busy), "{shown:?}");
}

#[cfg(unix)]
fn trace_to_file(ctx: &AppContext, public: &Path, to_file: &Path) -> Response {
    super::trace_to_symbol::handle_trace_to_symbol(
        &super::callgraph_side_copies_tests::request(
            "trace_to_symbol",
            json!({"file": public, "symbol": "entry", "toSymbol": "goal", "toFile": to_file}),
        ),
        ctx,
    )
}

/// The read policy decides a `toFile` before its existence does, whatever
/// the spelling: through a link to the checkout from outside it, in another
/// letter case, or outside the checkout altogether. A present and a missing
/// file under a denied folder get the same refusal.
#[cfg(unix)]
#[test]
fn session_callgraph_checks_destination_policy_before_existence_for_every_spelling() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let secret = f.main.join("src/secret");
    std::fs::create_dir(&secret).unwrap();
    std::fs::write(secret.join("present.rs"), "pub fn goal() {}\n").unwrap();
    let outside_secret = outside(&f, "outside_secret");
    std::fs::write(outside_secret.join("present.rs"), "pub fn goal() {}\n").unwrap();
    let alias = f.main.with_file_name("alias");
    std::os::unix::fs::symlink(&f.main, &alias).unwrap();
    let ctx = f.context();
    deny(&ctx, &secret);
    deny(&ctx, &outside_secret);
    settled(|| callers(&ctx, &public));

    let mut folders = vec![alias.join("src/secret"), outside_secret.clone()];
    // A case variant names the same folder only on a case-insensitive file
    // system.
    let upper = PathBuf::from(f.main.display().to_string().to_uppercase()).join("src/secret");
    if upper != secret && upper.join("present.rs").exists() {
        folders.push(upper);
    }
    for folder in folders {
        let present = trace_to_file(&ctx, &public, &folder.join("present.rs"));
        let absent = trace_to_file(&ctx, &public, &folder.join("absent.rs"));
        assert!(
            !present.success && !absent.success,
            "{present:?} / {absent:?}"
        );
        assert_ne!(
            absent.data["code"], "to_file_not_found",
            "{folder:?}: {absent:?}"
        );
        assert_eq!(
            present.data["code"], absent.data["code"],
            "{folder:?}: {present:?} / {absent:?}"
        );
        let deeper = trace_to_file(&ctx, &public, &folder.join("missing_dir/absent.rs"));
        assert_eq!(
            present.data["code"], deeper.data["code"],
            "{folder:?}: {present:?} / {deeper:?}"
        );
    }
}

/// A hard-link alias of a denied file that is deleted before the watcher
/// records the deletion still has its old graph facts in the view. Until the
/// refresh drops them, the member stays hidden and the answer is marked
/// incomplete.
#[cfg(unix)]
#[test]
fn session_callgraph_hides_a_deleted_alias_until_the_refresh() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let secret = outside(&f, "secrets").join("secret.rs");
    std::fs::write(
        &secret,
        "pub fn hidden_alias() -> u32 { crate::public::callee(1) }\n",
    )
    .unwrap();
    let alias = f.main.join("src/alias.rs");
    std::fs::hard_link(&secret, &alias).unwrap();
    let ctx = f.context();
    deny(&ctx, &secret);
    let before = settled(|| callers(&ctx, &public));
    assert!(!names(&before, "hidden_alias"), "{before:?}");

    std::fs::remove_file(&alias).unwrap();
    let after = callers(&ctx, &public);
    assert!(after.success, "{after:?}");
    assert!(!names(&after, "hidden_alias"), "{after:?}");
    assert!(!names(&after, "alias.rs"), "{after:?}");
    assert_eq!(after.data["complete"], false, "{after:?}");
}

/// Puts a readable file in place of `alias`, a second name of a denied file,
/// without telling the watcher.
#[cfg(unix)]
fn replace_with_readable(alias: &Path) {
    std::fs::remove_file(alias).unwrap();
    std::fs::write(
        alias,
        "pub fn replacement() -> u32 { crate::public::callee(3) }\n",
    )
    .unwrap();
}

/// A hard-link alias of a denied file replaced by a readable file before the
/// watcher records the change: the name now opens another file than the one
/// the graph's facts were parsed from. Those facts stay hidden and the answer
/// is incomplete until the refresh.
#[cfg(unix)]
#[test]
fn session_callgraph_hides_a_replaced_alias_until_the_refresh() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let secret = outside(&f, "secrets").join("secret.rs");
    std::fs::write(
        &secret,
        "pub fn hidden_alias() -> u32 { crate::public::callee(1) }\n",
    )
    .unwrap();
    let alias = f.main.join("src/alias.rs");
    std::fs::hard_link(&secret, &alias).unwrap();
    let ctx = f.context();
    deny(&ctx, &secret);
    let before = settled(|| callers(&ctx, &public));
    assert!(!names(&before, "hidden_alias"), "{before:?}");

    replace_with_readable(&alias);
    let after = callers(&ctx, &public);
    assert!(after.success, "{after:?}");
    assert!(!names(&after, "hidden_alias"), "{after:?}");
    assert!(!names(&after, "replacement"), "{after:?}");
    // The file may be read now, and the graph really has nothing of it yet.
    assert_eq!(
        after.data["skipped_files"],
        json!([{"file": "src/alias.rs", "reason": "could not be read"}]),
        "{after:?}"
    );
    assert_eq!(after.data["complete"], false, "{after:?}");

    ctx.data_note_paths(&[alias.clone()]);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    let refreshed = loop {
        let reply = settled(|| callers(&ctx, &public));
        if names(&reply, "replacement") {
            break reply;
        }
        assert!(std::time::Instant::now() < deadline, "{reply:?}");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_ne!(refreshed.data["complete"], false, "{refreshed:?}");
    assert!(!names(&refreshed, "skipped_files"), "{refreshed:?}");
}

/// The person closed the file after the graph had read it through its alias,
/// and no answer has classified the alias since. The first classification sees
/// a readable regular file with one name, but not the file the record
/// describes.
#[cfg(unix)]
#[test]
fn session_callgraph_cold_classification_hides_a_replaced_alias() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let secret = outside(&f, "secrets").join("secret.rs");
    std::fs::write(
        &secret,
        "pub fn hidden_alias() -> u32 { crate::public::callee(1) }\n",
    )
    .unwrap();
    let alias = f.main.join("src/alias.rs");
    std::fs::hard_link(&secret, &alias).unwrap();
    let ctx = f.context();
    let before = settled(|| callers(&ctx, &public));
    assert!(names(&before, "hidden_alias"), "{before:?}");
    deny(&ctx, &secret);

    replace_with_readable(&alias);
    let after = callers(&ctx, &public);
    assert!(after.success, "{after:?}");
    assert!(!names(&after, "hidden_alias"), "{after:?}");
    assert!(!names(&after, "alias.rs"), "{after:?}");
    assert_eq!(after.data["complete"], false, "{after:?}");
}

/// An editor saves a file under a new identity, and the file later has the
/// text again that the graph was built from. The graph is up to date then, so
/// no refresh follows, and its facts must be shown at once: after AFT opens
/// the checkout again and while it runs. The files here have a second name,
/// so that each query checks them on disk.
#[cfg(unix)]
#[test]
fn session_callgraph_shows_a_file_saved_again_with_the_text_the_graph_has() {
    let f = Fixture::new();
    let (public, private) = read_deny_graph(&f.main);
    let second_names = outside(&f, "second-names");
    let save_again = |round: u32| {
        for file in [&public, &private] {
            let name = file.file_name().unwrap().to_str().unwrap();
            let saved = file.with_file_name(format!("{name}.tmp"));
            std::fs::copy(file, &saved).unwrap();
            std::fs::hard_link(&saved, second_names.join(format!("{round}-{name}"))).unwrap();
            // The copy was made while `file` still existed, so the two have
            // different identities.
            std::fs::rename(&saved, file).unwrap();
        }
    };
    let assert_complete = |ctx: &AppContext, when: &str| {
        let reply = settled(|| callers(ctx, &public));
        assert!(reply.success, "{when}: {reply:?}");
        assert!(names(&reply, "private.rs"), "{when}: {reply:?}");
        assert_ne!(reply.data["complete"], false, "{when}: {reply:?}");
    };
    save_again(0);
    let first = f.context();
    assert_complete(&first, "at first");
    drop(first);

    save_again(1);
    let reopened = f.context();
    assert_complete(&reopened, "after a restart");

    save_again(2);
    reopened.data_note_paths(&[public.clone(), private.clone()]);
    assert_complete(&reopened, "while running");
}

/// A link into a denied folder is judged where it points, whether or not
/// its target exists: `trace_to_symbol`'s `toFile` and a plain read refuse a
/// link to a missing file the same way as a link to a present one.
#[cfg(unix)]
#[test]
fn session_reads_refuse_a_link_into_a_denied_folder_whether_or_not_its_target_exists() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let secret = f.main.join("src/secret");
    std::fs::create_dir(&secret).unwrap();
    std::fs::write(secret.join("present.rs"), "pub fn goal() {}\n").unwrap();
    let src = f.main.join("src");
    let chain = |len, end| {
        let name = |hop| format!("alias_{len}_{end}_{hop}");
        for hop in 0..len {
            let target = if hop + 1 == len {
                format!("secret/{end}")
            } else {
                name(hop + 1)
            };
            std::os::unix::fs::symlink(target, src.join(name(hop))).unwrap();
        }
        src.join(name(0))
    };
    let pairs =
        [1, 33, 40, 41, 45].map(|len| (len, chain(len, "present.rs"), chain(len, "absent.rs")));
    let cycle = src.join("alias_cycle");
    std::os::unix::fs::symlink("secret/back", &cycle).unwrap();
    std::os::unix::fs::symlink("../alias_cycle", secret.join("back")).unwrap();
    let ctx = f.context();
    deny(&ctx, &secret);
    settled(|| callers(&ctx, &public));

    let responses = |link: &Path| {
        [
            trace_to_file(&ctx, &public, link),
            super::read::handle_read(
                &super::callgraph_side_copies_tests::request("read", json!({"file": link})),
                &ctx,
            ),
        ]
    };
    for restricted in [false, true] {
        ctx.update_config(|config| {
            config.file_access.outside_project = if restricted {
                aft_base::config::OutsideProject::Refuse
            } else {
                aft_base::config::OutsideProject::Ask
            }
        });
        for (len, present, absent) in &pairs {
            for (present, absent) in responses(present).into_iter().zip(responses(absent)) {
                assert!(
                    !present.success && !absent.success,
                    "{len} hops: {present:?} / {absent:?}"
                );
                assert_eq!(
                    present.data["code"], absent.data["code"],
                    "{len} hops: {present:?} / {absent:?}"
                );
                let code = present.data["code"].as_str().unwrap();
                assert!(
                    match len {
                        1 => code == "denied_floor",
                        41.. => code == "path_access_denied",
                        _ => matches!(code, "denied_floor" | "path_access_denied"),
                    },
                    "{len} hops: {present:?}"
                );
            }
        }
        for response in responses(&cycle) {
            assert!(!response.success, "{response:?}");
            assert_eq!(response.data["code"], "path_access_denied", "{response:?}");
        }
    }
}

#[cfg(unix)]
#[test]
fn session_reads_refuse_links_at_a_denied_location_even_if_the_target_is_allowed() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let secret = f.main.join("src/secret");
    std::fs::create_dir(&secret).unwrap();
    std::os::unix::fs::symlink("../public.rs", secret.join("live.rs")).unwrap();
    std::os::unix::fs::symlink("../missing.rs", secret.join("dangling.rs")).unwrap();
    let via_alias = f.main.join("src/linked_dir");
    std::os::unix::fs::symlink("secret", &via_alias).unwrap();
    let ctx = f.context();
    deny(&ctx, &secret);
    settled(|| callers(&ctx, &public));

    let read = |file: &Path| {
        super::read::handle_read(
            &super::callgraph_side_copies_tests::request("read", json!({"file": file})),
            &ctx,
        )
    };
    for restricted in [false, true] {
        ctx.update_config(|config| {
            config.file_access.outside_project = if restricted {
                aft_base::config::OutsideProject::Refuse
            } else {
                aft_base::config::OutsideProject::Ask
            }
        });
        assert!(read(&public).success);
        assert!(trace_to_file(&ctx, &public, &public).success);
        for dir in [&secret, &via_alias] {
            for name in ["missing.rs", "dangling.rs", "live.rs"] {
                let path = dir.join(name);
                for response in [read(&path), trace_to_file(&ctx, &public, &path)] {
                    assert!(!response.success, "{path:?}: {response:?}");
                    assert_eq!(
                        response.data["code"], "denied_floor",
                        "{path:?}: {response:?}"
                    );
                }
            }
        }
    }
}

#[cfg(unix)]
fn read_and_trace(ctx: &AppContext, public: &Path, file: &Path) -> [Response; 2] {
    [
        super::read::handle_read(
            &super::callgraph_side_copies_tests::request("read", json!({"file": file})),
            ctx,
        ),
        trace_to_file(ctx, public, file),
    ]
}

#[cfg(unix)]
#[test]
fn session_callgraph_refuses_directory_links_in_denied_folders() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let secret = f.main.join("src/secret");
    std::fs::create_dir(&secret).unwrap();
    let link = secret.join("dirlink");
    let ctx = f.context();
    deny(&ctx, &secret);
    settled(|| callers(&ctx, &public));

    for restricted in [false, true] {
        ctx.update_config(|config| {
            config.file_access.outside_project = if restricted {
                aft_base::config::OutsideProject::Refuse
            } else {
                aft_base::config::OutsideProject::Ask
            }
        });
        for name in ["absent.rs", "public.rs"] {
            let path = link.join(name);
            let absent = read_and_trace(&ctx, &public, &path);
            std::os::unix::fs::symlink("..", &link).unwrap();
            let through_link = read_and_trace(&ctx, &public, &path);
            std::fs::remove_file(&link).unwrap();
            for (absent, through_link) in absent.into_iter().zip(through_link) {
                assert_eq!(absent.data["code"], "denied_floor", "{absent:?}");
                assert!(!through_link.success, "{through_link:?}");
                assert_eq!(through_link.data, absent.data, "{path:?}");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn session_callgraph_refuses_middle_links_in_denied_folders() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let secret = f.main.join("src/secret");
    std::fs::create_dir(&secret).unwrap();
    let first = f.main.join("src/hop1.rs");
    let middle = secret.join("hop2.rs");
    std::os::unix::fs::symlink("secret/hop2.rs", &first).unwrap();
    let ctx = f.context();
    deny(&ctx, &secret);
    settled(|| callers(&ctx, &public));

    for restricted in [false, true] {
        ctx.update_config(|config| {
            config.file_access.outside_project = if restricted {
                aft_base::config::OutsideProject::Refuse
            } else {
                aft_base::config::OutsideProject::Ask
            }
        });
        let absent = read_and_trace(&ctx, &public, &first);
        for target in ["../public.rs", "../absent.rs"] {
            std::os::unix::fs::symlink(target, &middle).unwrap();
            for (absent, through_link) in absent.iter().zip(read_and_trace(&ctx, &public, &first)) {
                assert_eq!(absent.data["code"], "denied_floor", "{absent:?}");
                assert!(!through_link.success, "{through_link:?}");
                assert_eq!(through_link.data, absent.data, "{target}");
            }
            std::fs::remove_file(&middle).unwrap();
        }
    }
}

#[cfg(unix)]
#[test]
fn session_callgraph_refuses_outside_links_like_other_outside_paths() {
    let f = Fixture::new();
    let (public, _) = read_deny_graph(&f.main);
    let secret = outside(&f, "outside_secret");
    let path = secret.join("outside.rs");
    let ctx = f.context();
    deny(&ctx, &secret);
    settled(|| callers(&ctx, &public));

    for (restricted, code) in [(false, "denied_floor"), (true, "path_outside_root")] {
        ctx.update_config(|config| {
            config.file_access.outside_project = if restricted {
                aft_base::config::OutsideProject::Refuse
            } else {
                aft_base::config::OutsideProject::Ask
            }
        });
        let absent = read_and_trace(&ctx, &public, &path);
        std::fs::write(&path, "pub fn goal() {}\n").unwrap();
        let regular = read_and_trace(&ctx, &public, &path);
        std::fs::remove_file(&path).unwrap();
        for (absent, regular) in absent.iter().zip(regular) {
            assert_eq!(absent.data["code"], code, "{absent:?}");
            assert_eq!(regular.data, absent.data);
        }
        for target in [&public, &f.main.join("src/absent.rs")] {
            std::os::unix::fs::symlink(target, &path).unwrap();
            for (absent, through_link) in absent.iter().zip(read_and_trace(&ctx, &public, &path)) {
                assert!(!through_link.success, "{through_link:?}");
                assert_eq!(through_link.data, absent.data, "{target:?}");
            }
            std::fs::remove_file(&path).unwrap();
        }
    }
}
