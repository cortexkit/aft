//! The AFT status bar as a standalone (NDJSON) agent sees it: a trailing line of
//! the tool-result text, emitted when a count changes and not on an unchanged
//! result. A standalone bridge has no fleet holder, so nothing else renders it.

use std::path::Path;
use std::time::Duration;

use aft::config::Config;
use aft::context::AppContext;
use aft::parser::TreeSitterProvider;
use aft::protocol::Response;
use aft::response_finalize::finalize_response;
use serde_json::{json, Value};

use crate::test_helpers::AftProcess;

const SESSION: &str = "status-bar-text-session";

fn agent_text(aft: &mut AftProcess, id: &str, name: &str, arguments: Value) -> String {
    let response = aft.send_with_timeout(
        &serde_json::to_string(&json!({
            "id": id,
            "command": "tool_call",
            "session_id": SESSION,
            "name": name,
            "arguments": arguments,
        }))
        .expect("serialize tool_call"),
        Duration::from_secs(60),
    );
    assert_eq!(response["success"], true, "{name} failed: {response:?}");
    assert!(
        response.get("status_bar").is_none(),
        "the bar never rides as a structured field: {response:?}"
    );
    response["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{name} response missing text: {response:?}"))
        .to_string()
}

/// The trailing status-bar line, if the text ends with one. Diagnostics may or
/// may not have reported on a given machine, so callers match the Tier-2 tail.
fn trailing_bar(text: &str) -> Option<&str> {
    let (_, last) = text.rsplit_once("\n\n")?;
    (last.starts_with("[AFT E") && last.ends_with(']')).then_some(last)
}

fn inspect(aft: &mut AftProcess, id: &str) -> String {
    agent_text(aft, id, "aft_inspect", json!({}))
}

/// Whether an inspect reply lists the TODO count among the checks it could not
/// finish, as opposed to reporting a count (`TODOs: 1 (...)`).
fn todo_count_unfinished(text: &str) -> bool {
    let reports_count = text.lines().any(|line| {
        line.strip_prefix("TODOs: ")
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    });
    !reports_count && text.lines().any(|line| line.starts_with("- TODOs: "))
}

/// Inspect until the reply carries a TODO count, the first event that can put
/// a TODO count in the status bar.
///
/// On a cold start the TODO count waits for the index store's first build. On
/// a slow runner the inspect request's wait budget can run out before that
/// build lands, and the reply then lists TODOs as unfinished. Such a reply
/// publishes no TODO count, and with no diagnostics producer for the fixture
/// the bar has nothing to show, so it is left off. Leaving it off records no
/// bar as shown, so the reply that does carry the count must still show its
/// bar. Any other reply is returned unchanged for the caller's assertions.
fn inspect_until_todos_counted(aft: &mut AftProcess, id: &str) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    let mut attempt = 1;
    loop {
        let text = inspect(aft, &format!("{id}-attempt-{attempt}"));
        if !todo_count_unfinished(&text) {
            return text;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "inspect never finished the TODO count: {text:?}"
        );
        assert!(
            trailing_bar(&text).is_none_or(|bar| bar.ends_with(" | T?]")),
            "a reply without a TODO count must not show one in the bar: {text:?}"
        );
        attempt += 1;
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The retry condition holds for the reply a slow Windows runner returned when
/// the TODO count had not finished, and not once a count is reported.
#[test]
fn unfinished_todo_count_is_told_apart_from_a_reported_count() {
    let unfinished = "PARTIAL: Dead code: still building. Retry in about a minute. 1 more gap at the end.\n\nDuplicates: 0 duplicated lines (0.0% of 2 analyzed lines) across 0 files, 0 groups\nComplexity: 0 functions at 10 or more.\nUnused exports: 1:\n  a.ts::a\n\nNot checked:\n- Dead code: still building. Retry in about a minute.\n- TODOs: didn't finish this time. Retry.";
    assert!(todo_count_unfinished(unfinished));
    let counted = "FRESH\nTODOs: 1 (BUG 0, FIXME 0, HACK 0, TODO 1, XXX 0)\n\n[AFT E? W? | T1]";
    assert!(!todo_count_unfinished(counted));
    // A reply that fails for another reason is left to the caller's assertions.
    assert!(!todo_count_unfinished(
        "PARTIAL: Dead code: still building."
    ));
}

fn read(aft: &mut AftProcess, id: &str, file: &Path) -> String {
    agent_text(aft, id, "read", json!({ "filePath": file }))
}

#[test]
fn standalone_status_bar_trails_text_on_change_and_not_on_unchanged_result() {
    let project = tempfile::tempdir().expect("status bar project");
    let file = project.path().join("a.ts");
    std::fs::write(&file, "// TODO: first\nexport const a = 1;\n").expect("write fixture");
    let mut aft = AftProcess::spawn();
    aft.opt_into_status_bar();
    aft.configure(project.path());

    // Inspect produces the TODO count. The bar carries no dead-code,
    // unused-export or duplicate segment: those analyses run only inside
    // aft_inspect.
    let text = inspect_until_todos_counted(&mut aft, "inspect-1");
    let bar = trailing_bar(&text).unwrap_or_else(|| panic!("no trailing bar: {text:?}"));
    assert!(bar.ends_with(" | T1]"), "unexpected bar {bar:?}");
    assert!(
        !bar.contains(" D") && !bar.contains('~'),
        "unexpected bar {bar:?}"
    );

    let text = read(&mut aft, "read-unchanged", &file);
    // The contract is that the bar is emitted only when it changes. A late
    // diagnostics report between the two calls is a real change and may be
    // shown. Repeating the identical bar is what must never happen.
    if let Some(next) = trailing_bar(&text) {
        assert_ne!(
            next, bar,
            "an unchanged result must not repeat the bar: {text:?}"
        );
    } else {
        assert!(
            !text.contains("[AFT "),
            "a bar may only trail the text: {text:?}"
        );
    }

    std::fs::write(
        &file,
        "// TODO: first\n// TODO: second\nexport const a = 1;\n",
    )
    .expect("rewrite fixture");
    let text = inspect(&mut aft, "inspect-2");
    assert!(
        text.contains("TODOs: 2 ("),
        "inspect missed the edit: {text:?}"
    );
    let next = read(&mut aft, "read-after-inspect", &file);
    if let Some(bar) = trailing_bar(&text) {
        assert!(bar.ends_with("| T2]"), "unexpected bar: {bar:?}");
        assert_ne!(trailing_bar(&next), Some(bar), "unchanged bar repeated");
    } else {
        // A busy diagnostics manager defers the entire bar without consuming
        // the change. The next reply can show the already computed TODO count.
        assert!(
            trailing_bar(&next).is_some_and(|bar| bar.ends_with("| T2]")),
            "changed TODO count not shown: inspect={text:?}, next read={next:?}"
        );
    }

    assert!(aft.shutdown().success());
}

#[test]
fn busy_diagnostics_defers_an_inspect_bar_without_consuming_the_todo_change() {
    let ctx = AppContext::new(
        Box::new(TreeSitterProvider::new()),
        crate::context_storage::isolate(Config::default()),
    );
    let read = |id| {
        let mut reply = Response::success(id, json!({"text": "file contents"}));
        finalize_response(&mut reply, &ctx, SESSION, "read");
        reply.data["text"].as_str().expect("read text").to_owned()
    };

    ctx.update_status_bar_todos(Some(1));
    let first = read("read-before-inspect");
    assert!(trailing_bar(&first).is_some_and(|bar| bar.ends_with("| T1]")));

    // Start at the boundary where inspect has produced its text and published
    // the verified count, but the standalone loop has not finalized the reply.
    let inspect_text = "FRESH\nTODOs: 2 (BUG 0, FIXME 0, HACK 0, TODO 2, XXX 0)";
    ctx.update_status_bar_todos(Some(2));
    let held = ctx.lsp();
    let reply = std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = &ctx;
        scope.spawn(move || {
            let mut reply = Response::success("inspect-2", json!({"text": inspect_text}));
            finalize_response(&mut reply, ctx, SESSION, "aft_inspect");
            let _ = tx.send(reply);
        });
        let reply = rx.recv_timeout(Duration::from_secs(30));
        drop(held);
        reply.expect("finalization must not wait for the busy manager")
    });
    assert_eq!(reply.data["text"], inspect_text);

    let next = read("read-after-inspect");
    assert!(trailing_bar(&next).is_some_and(|bar| bar.ends_with("| T2]")));
    assert_eq!(read("read-unchanged"), "file contents");
}

/// The TODO count comes from the index store, which hears of an edit made
/// outside AFT only through the file watcher. An inspect sent right after such
/// an edit must count the edited file as it now is, even though the watcher's
/// event may not have been handed on yet (FSEvents and Windows notifications
/// arrive later than inotify, and every platform holds a change for a short
/// flush window before passing it on).
#[test]
fn inspect_right_after_an_outside_edit_counts_the_edited_todos() {
    let project = tempfile::tempdir().expect("todo count project");
    let file = project.path().join("a.ts");
    std::fs::write(&file, "// TODO: first\nexport const a = 1;\n").expect("write fixture");
    let mut aft = AftProcess::spawn_with_real_watcher();
    aft.opt_into_status_bar();
    aft.configure(project.path());

    let text = inspect_until_todos_counted(&mut aft, "inspect-before");
    let bar = trailing_bar(&text).unwrap_or_else(|| panic!("no trailing bar: {text:?}"));
    assert!(bar.ends_with("| T1]"), "unexpected bar {bar:?}");

    std::fs::write(
        &file,
        "// TODO: first\n// TODO: second\n// TODO: third\nexport const a = 1;\n",
    )
    .expect("rewrite fixture");
    let text = inspect(&mut aft, "inspect-after");
    let bar = trailing_bar(&text).unwrap_or_else(|| panic!("no trailing bar: {text:?}"));
    assert!(
        bar.ends_with("| T3]"),
        "the outside edit's TODOs are not counted: {bar:?} in {text:?}"
    );

    assert!(aft.shutdown().success());
}
