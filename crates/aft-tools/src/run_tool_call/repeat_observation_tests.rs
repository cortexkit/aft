use std::sync::{Arc, Mutex};

use super::*;
use crate::protocol::BgTaskStatus;

#[derive(Debug, Default)]
struct RepeatNotices(Mutex<Vec<Option<&'static str>>>);

impl aft_base::pending_notices::NoticeSink for RepeatNotices {
    fn send(&self, notice: &Notice) {
        self.0
            .lock()
            .unwrap()
            .push(notice.template.as_ref().map(|(id, _)| *id));
    }
}

fn repeat_context() -> (tempfile::TempDir, AppContext) {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    (temp, ctx)
}

fn assert_direct_status_repeats(status_reply: impl Fn() -> Response) {
    let (_temp, ctx) = repeat_context();
    let notices = Arc::new(RepeatNotices::default());
    let start = Instant::now();
    for index in 0..3 {
        let now = start + Duration::from_secs(16 * index);
        let observe = |tool: &str, args: Value, mut response: Response, body: &str| {
            response.notices.route = Some(notices.clone());
            let mut text = body.to_owned();
            RepeatObservation::for_agent_call("owner", tool, &args, false, false, true)
                .unwrap()
                .observe_at(&ctx, &mut response, &mut text, now);
            assert_eq!(text, body, "routed notices do not modify the tool text");
            std::mem::take(&mut *notices.0.lock().unwrap())
        };
        let sent = observe(
            "bash_status",
            json!({"taskId": "task-1"}),
            status_reply(),
            "stable task snapshot",
        );
        if index == 2 {
            assert_eq!(sent, [Some(crate::response_finalize::IDENTICAL)]);
        } else {
            assert!(sent.is_empty(), "unexpected repeat notice at call {index}");
        }
        assert!(observe(
            "bash",
            json!({"command": format!("sleep {}", index + 1)}),
            Response::success("shell", json!({})),
            "shell output",
        )
        .is_empty());
    }
}

#[test]
fn direct_status_repeats_warn_for_running_and_terminal_tasks() {
    for status in [
        BgTaskStatus::Running,
        BgTaskStatus::Completed,
        BgTaskStatus::Failed,
    ] {
        assert_direct_status_repeats(|| Response::success("status", json!({"status": status})));
    }
}

#[test]
fn direct_status_lookup_error_repeats_still_warn() {
    assert_direct_status_repeats(|| {
        Response::error_with_data(
            "status",
            "artifact_refused",
            "artifact read refused",
            json!({"status": BgTaskStatus::Completed}),
        )
    });
}

#[test]
fn reported_shell_file_changes_do_not_get_a_repeat_notice() {
    let (_temp, ctx) = repeat_context();
    let notices = Arc::new(RepeatNotices::default());
    let start = Instant::now();
    for (tool, report) in [
        (
            "bash",
            json!({"files": [{"path": "out.txt", "status": "modified"}]}),
        ),
        (
            "powershell",
            json!({"files": [], "changed_files_list_envelope": {"total": {"kind": "at_least", "value": 1}}}),
        ),
    ] {
        let observe = |seconds, report| {
            let args = json!({"command": "run generator"});
            let mut response = Response::success("shell", json!({"_bash_changed_files": report}));
            response.notices.route = Some(notices.clone());
            RepeatObservation::for_agent_call(tool, tool, &args, false, false, true)
                .unwrap()
                .observe_at(
                    &ctx,
                    &mut response,
                    &mut "generator output".into(),
                    start + Duration::from_secs(seconds),
                );
            std::mem::take(&mut *notices.0.lock().unwrap())
        };
        let no_changes = json!({"files": []});
        assert!(observe(0, no_changes.clone()).is_empty());
        assert!(observe(16, no_changes.clone()).is_empty());
        assert_eq!(
            observe(32, no_changes.clone()),
            [Some(crate::response_finalize::IDENTICAL)]
        );
        assert!(observe(48, report).is_empty(), "{tool} reported changes");
        assert!(
            observe(64, no_changes).is_empty(),
            "{tool} must start a new history after the write"
        );
    }
}

fn ask_token_of(response: &Response) -> String {
    response.data[crate::run_tool_call::REPEAT_ASK_TOKEN_FIELD]
        .as_str()
        .expect("permission ask must emit a repeat_ask_token")
        .to_string()
}

fn with_ask_token(args: &Value, token: &str) -> Value {
    let mut next = args.clone();
    next.as_object_mut().unwrap().insert(
        crate::run_tool_call::REPEAT_ASK_TOKEN_FIELD.to_string(),
        json!(token),
    );
    next
}

#[test]
fn permission_retry_replaces_provisional_ask_and_does_not_pollute_output_hash() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"path": "/outside/secret.txt"});
    let start = Instant::now();

    // Logical call #1: initial ask -> granted retry carrying the ask's token
    // returns real body. The ask is recorded provisionally (count = 1), then
    // replaced in place by the matching retry so count stays 1 and ask text
    // never enters output fingerprint history.
    let mut ask = Response::error(
        "ask-1",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "approval required",
    );
    let mut ask_text = "approval required".to_string();
    RepeatObservation::for_agent_call("perm-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut ask, &mut ask_text, start);
    let tok1 = ask_token_of(&ask);
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("perm-sess")
            .copied(),
        None,
        "initial pending ask must not count as a completed observation before host verdict"
    );

    let mut ok1 = Response::success("ok-1", json!({"content": "real body"}));
    let mut ok1_text = "real body".to_string();
    RepeatObservation::for_agent_call(
        "perm-sess",
        "read",
        &with_ask_token(&args, &tok1),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut ok1,
        &mut ok1_text,
        start + Duration::from_secs(5),
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("perm-sess")
            .copied(),
        Some(1),
        "granted retry must replace the provisional ask rather than counting twice"
    );

    // Logical call #2: ask -> granted retry (now count = 2, below FIRE_COUNT).
    let mut ask2 = Response::error(
        "ask-2",
        crate::access_policy::ACCESS_ASK_REQUIRED,
        "consent required",
    );
    let mut ask2_text = "consent required".to_string();
    RepeatObservation::for_agent_call("perm-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(
            &ctx,
            &mut ask2,
            &mut ask2_text,
            start + Duration::from_secs(20),
        );
    let tok2 = ask_token_of(&ask2);
    let mut ok2 = Response::success("ok-2", json!({"content": "real body"}));
    let mut ok2_text = "real body".to_string();
    let retry_args = json!({
        "path": "/outside/secret.txt",
        "permissions_granted": ["outside:tok-2"],
        crate::run_tool_call::REPEAT_ASK_TOKEN_FIELD: tok2,
    });
    RepeatObservation::for_agent_call("perm-sess", "read", &retry_args, false, false, false)
        .unwrap()
        .observe_at(
            &ctx,
            &mut ok2,
            &mut ok2_text,
            start + Duration::from_secs(25),
        );
    assert!(
        !ok2_text.contains("same arguments"),
        "2nd logical call must not fire: {ok2_text}"
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("perm-sess")
            .copied(),
        Some(2),
    );

    // Logical call #3: ask -> granted retry fires with IDENTICAL (not DRIFTING),
    // proving no ask prompt text remained in the output fingerprint history.
    let notices = Arc::new(RepeatNotices::default());
    let mut ask3 = Response::error(
        "ask-3",
        aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE,
        "sandbox escape required",
    );
    ask3.notices.route = Some(notices.clone());
    let mut ask3_text = "sandbox escape required".to_string();
    RepeatObservation::for_agent_call("perm-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(
            &ctx,
            &mut ask3,
            &mut ask3_text,
            start + Duration::from_secs(40),
        );
    let tok3 = ask_token_of(&ask3);
    let mut third = Response::success("ok-3", json!({"content": "real body"}));
    third.notices.route = Some(notices.clone());
    let mut text = "real body".to_string();
    RepeatObservation::for_agent_call(
        "perm-sess",
        "read",
        &with_ask_token(&args, &tok3),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(&ctx, &mut third, &mut text, start + Duration::from_secs(45));
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("perm-sess")
            .copied(),
        Some(3),
    );
    assert_eq!(
        *notices.0.lock().unwrap(),
        vec![Some(crate::response_finalize::IDENTICAL)]
    );
}

#[test]
fn two_grant_search_retry_counts_as_single_logical_call() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let search_args = json!({
        "query": "needle",
        "path": "/outside/workspace",
    });
    let start = Instant::now();
    let notices = Arc::new(RepeatNotices::default());

    // Round 1 (no grant): asks for outside repo A.
    let mut ask_a = Response::error(
        "search-ask-a",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow read of /outside/workspace/repo-a?",
    );
    ask_a.notices.route = Some(notices.clone());
    let mut ask_a_text = "allow read of /outside/workspace/repo-a?".to_string();
    RepeatObservation::for_agent_call(
        "search-sess",
        "aft_search",
        &search_args,
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(&ctx, &mut ask_a, &mut ask_a_text, start);
    let tok_a = ask_token_of(&ask_a);

    // Round 2 (grant A + tok_a): asks for outside repo B. Replaces ask A in place.
    let mut ask_b = Response::error(
        "search-ask-b",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow read of /outside/workspace/repo-b?",
    );
    ask_b.notices.route = Some(notices.clone());
    let mut ask_b_text = "allow read of /outside/workspace/repo-b?".to_string();
    let retry_a_args = json!({
        "query": "needle",
        "path": "/outside/workspace",
        "permissions_granted": ["outside:repo-a"],
        crate::run_tool_call::REPEAT_ASK_TOKEN_FIELD: tok_a,
    });
    RepeatObservation::for_agent_call(
        "search-sess",
        "aft_search",
        &retry_a_args,
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut ask_b,
        &mut ask_b_text,
        start + Duration::from_secs(20),
    );
    let tok_b = ask_token_of(&ask_b);
    assert_ne!(
        tok_b, tok_a,
        "second ask in same retry chain rotates to a fresh token so stale round-1 denials cannot settle round 2"
    );

    // Round 3 (grants A + B + tok_b): succeeds with real search results.
    let mut ok = Response::success("search-ok", json!({"matches": ["hit1"]}));
    ok.notices.route = Some(notices.clone());
    let mut ok_text = "repo-a/lib.rs:1 needle\nrepo-b/lib.rs:2 needle".to_string();
    let retry_ab_args = json!({
        "query": "needle",
        "path": "/outside/workspace",
        "permissions_granted": ["outside:repo-a", "outside:repo-b"],
        crate::run_tool_call::REPEAT_ASK_TOKEN_FIELD: tok_b,
    });
    RepeatObservation::for_agent_call(
        "search-sess",
        "aft_search",
        &retry_ab_args,
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(&ctx, &mut ok, &mut ok_text, start + Duration::from_secs(40));

    assert!(
        notices.0.lock().unwrap().is_empty(),
        "a single logical search needing two grants must not trip the repeat breaker"
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("search-sess")
            .copied(),
        Some(1),
        "two-grant search retry must record exactly one observation"
    );

    // Two more completed identical searches later bring the logical count to 3
    // and fire IDENTICAL (confirming neither ask text entered output history).
    for (idx, offset) in [(1, 60_u64), (2, 85_u64)] {
        let mut resp = Response::success(format!("search-ok-{idx}"), json!({"matches": ["hit1"]}));
        resp.notices.route = Some(notices.clone());
        let mut body = "repo-a/lib.rs:1 needle\nrepo-b/lib.rs:2 needle".to_string();
        RepeatObservation::for_agent_call(
            "search-sess",
            "aft_search",
            &search_args,
            false,
            false,
            false,
        )
        .unwrap()
        .observe_at(
            &ctx,
            &mut resp,
            &mut body,
            start + Duration::from_secs(offset),
        );
    }
    assert_eq!(
        *notices.0.lock().unwrap(),
        vec![Some(crate::response_finalize::IDENTICAL)],
        "3rd logical search must fire with IDENTICAL output"
    );
}

#[test]
fn repeated_caller_aborted_denied_call_fires_on_terminal_settlement() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"path": "/outside/secret.txt"});
    let start = Instant::now();
    let notices = Arc::new(RepeatNotices::default());
    let denial_output = aft_engine::repeat_state::RepeatOutput {
        text_hash: crate::response_finalize::repeat_breaker::output_hash("Permission denied"),
        attachment_hash: None,
    };

    // Simulate a host loop that receives `permission_required`, gets a refusal
    // from the user/policy, and settles the refusal with `settle_permission_denial_at`.
    // The ask itself must never emit a reminder; the 3rd terminal refusal fires
    // IDENTICAL so the host attaches the reminder to the error shown to the model.
    let mut fired = Vec::new();
    for idx in 0..3_u64 {
        let mut ask = Response::error(
            format!("denied-ask-{idx}"),
            crate::protocol::ERROR_PERMISSION_REQUIRED,
            "approval required for /outside/secret.txt",
        );
        ask.notices.route = Some(notices.clone());
        let mut text = "approval required for /outside/secret.txt".to_string();
        let t = start + Duration::from_secs(idx * 20);
        RepeatObservation::for_agent_call("abort-sess", "read", &args, false, false, false)
            .unwrap()
            .observe_at(&ctx, &mut ask, &mut text, t);
        let token = ask_token_of(&ask);
        assert!(
            notices.0.lock().unwrap().is_empty(),
            "intermediate ask must not emit a reminder before host verdict"
        );
        if let Some(intervention) =
            ctx.repeat_breaker()
                .settle_permission_denial_at("abort-sess", &token, denial_output, t)
        {
            fired.push(intervention);
        }
        assert_eq!(
            aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
                .get("abort-sess")
                .copied(),
            Some((idx + 1) as usize),
            "caller-aborted call #{idx} must leave exactly one observation"
        );
    }

    assert_eq!(fired.len(), 1, "3rd terminal refusal must fire once");
    assert!(fired[0].outputs_identical);
    assert_eq!(fired[0].count, 3);
}

#[test]
fn multi_grant_call_denied_on_second_grant_keeps_single_observation() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"query": "needle", "path": "/outside/workspace"});
    let start = Instant::now();

    // Grant A is approved, then Grant B is asked and the user denies Grant B.
    let mut ask_a = Response::error(
        "deny-b-1",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow repo-a?",
    );
    let mut text_a = "allow repo-a?".to_string();
    RepeatObservation::for_agent_call("deny-b-sess", "aft_search", &args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut ask_a, &mut text_a, start);
    let tok_a = ask_token_of(&ask_a);

    let mut ask_b = Response::error(
        "deny-b-2",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow repo-b?",
    );
    let mut text_b = "allow repo-b?".to_string();
    let retry_args = json!({
        "query": "needle",
        "path": "/outside/workspace",
        "permissions_granted": ["outside:repo-a"],
        crate::run_tool_call::REPEAT_ASK_TOKEN_FIELD: tok_a,
    });
    RepeatObservation::for_agent_call(
        "deny-b-sess",
        "aft_search",
        &retry_args,
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut ask_b,
        &mut text_b,
        start + Duration::from_secs(5),
    );
    let tok_b = ask_token_of(&ask_b);
    let denial_output = aft_engine::repeat_state::RepeatOutput {
        text_hash: crate::response_finalize::repeat_breaker::output_hash("Permission denied"),
        attachment_hash: None,
    };
    let _ = ctx.repeat_breaker().settle_permission_denial_at(
        "deny-b-sess",
        &tok_b,
        denial_output,
        start + Duration::from_secs(5),
    );

    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("deny-b-sess")
            .copied(),
        Some(1),
        "a call denied on its second grant must retain exactly 1 observation"
    );
}

#[test]
fn interleaved_identical_calls_keep_separate_ask_tokens_and_unmatched_ask_does_not_drift_real_outputs(
) {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"path": "/outside/shared.txt"});
    let start = Instant::now();
    let notices = Arc::new(RepeatNotices::default());

    // Call A asks at t=0; before Call A resolves, Call B (same args) asks at t=5.
    let mut ask_a = Response::error(
        "interleave-a",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow A?",
    );
    let mut ask_a_text = "allow A?".to_string();
    RepeatObservation::for_agent_call("interleave-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut ask_a, &mut ask_a_text, start);
    let tok_a = ask_token_of(&ask_a);

    let mut ask_b = Response::error(
        "interleave-b",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow B?",
    );
    let mut ask_b_text = "allow B?".to_string();
    RepeatObservation::for_agent_call("interleave-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(
            &ctx,
            &mut ask_b,
            &mut ask_b_text,
            start + Duration::from_secs(5),
        );
    let tok_b = ask_token_of(&ask_b);
    assert_ne!(
        tok_a, tok_b,
        "concurrent identical calls must receive distinct ask tokens"
    );

    // Call A is approved and succeeds at t=10 — it must replace ONLY ask A,
    // leaving Call B's pending ask intact (only 1 completed observation so far;
    // Call B is still in flight and must not inflate completed repeat counts).
    let mut ok_a = Response::success("interleave-ok-a", json!({"content": "same file"}));
    let mut ok_a_text = "same file".to_string();
    RepeatObservation::for_agent_call(
        "interleave-sess",
        "read",
        &with_ask_token(&args, &tok_a),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut ok_a,
        &mut ok_a_text,
        start + Duration::from_secs(10),
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("interleave-sess")
            .copied(),
        Some(1),
        "Call A's retry must record 1 completed observation while Call B remains pending"
    );

    // Call B is still pending; now settle Call B as denied at t=20 using tok_b.
    // If Call A had mistakenly consumed Call B's slot, settling tok_b would be a
    // no-op and the completed count would stay 1 instead of becoming 2.
    let denial_output = aft_engine::repeat_state::RepeatOutput {
        text_hash: crate::response_finalize::repeat_breaker::output_hash("Permission denied"),
        attachment_hash: None,
    };
    assert!(
        ctx.repeat_breaker()
            .settle_permission_denial_at(
                "interleave-sess",
                &tok_b,
                denial_output,
                start + Duration::from_secs(20),
            )
            .is_none(),
        "2nd completed observation must not fire yet"
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("interleave-sess")
            .copied(),
        Some(2),
        "settling Call B's own token after Call A finished must still resolve Call B"
    );

    // A fresh Call C carrying inherited permissions (no retry token) succeeds
    // at t=40. Total completed observations = 3 (A + denied B + C) and since
    // Call A's output differed from Call B's refusal, Call C fires.
    let mut ok_c = Response::success("interleave-ok-c", json!({"content": "same file"}));
    ok_c.notices.route = Some(notices.clone());
    let mut ok_c_text = "same file".to_string();
    let fresh_with_inherited_grants = json!({
        "path": "/outside/shared.txt",
        "permissions_granted": ["outside:inherited"],
    });
    RepeatObservation::for_agent_call(
        "interleave-sess",
        "read",
        &fresh_with_inherited_grants,
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut ok_c,
        &mut ok_c_text,
        start + Duration::from_secs(40),
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("interleave-sess")
            .copied(),
        Some(3),
        "Call A + settled Call B + fresh Call C must total 3 completed observations"
    );
    assert_eq!(
        notices.0.lock().unwrap().len(),
        1,
        "3rd completed call past 30s must emit one reminder"
    );
}

#[test]
fn pending_sibling_asks_never_inflate_single_completed_answer_into_repeat() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"path": "/outside/shared.txt"});
    let start = Instant::now();
    let notices = Arc::new(RepeatNotices::default());

    // Two concurrent sibling asks are still awaiting host prompts at t=0 and t=5.
    for (id, offset) in [("pend-1", 0_u64), ("pend-2", 5_u64)] {
        let mut ask = Response::error(id, crate::protocol::ERROR_PERMISSION_REQUIRED, "allow?");
        let mut text = "allow?".to_string();
        RepeatObservation::for_agent_call("pend-sess", "read", &args, false, false, false)
            .unwrap()
            .observe_at(
                &ctx,
                &mut ask,
                &mut text,
                start + Duration::from_secs(offset),
            );
    }

    // A single completed answer arrives at t=40. With only 1 completed call,
    // the breaker MUST NOT count the two still-pending siblings as prior
    // identical answers and fire on the first finished call.
    let mut ok = Response::success("pend-ok", json!({"content": "same file"}));
    ok.notices.route = Some(notices.clone());
    let mut ok_text = "same file".to_string();
    RepeatObservation::for_agent_call("pend-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut ok, &mut ok_text, start + Duration::from_secs(40));

    assert!(
        notices.0.lock().unwrap().is_empty(),
        "pending sibling asks must not make one finished answer look like three identical answers"
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("pend-sess")
            .copied(),
        Some(1)
    );
}

#[test]
fn replayed_retry_and_raced_denial_never_double_count_and_unrelated_reset_preserves_pending_ask() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"path": "/outside/raced.txt"});
    let start = Instant::now();

    // 1) Issue a pending ask, then run an unrelated workspace mutation (write)
    // and a shell file-change reset — both clear completed read history, NOT
    // the in-flight pending ask.
    let mut ask = Response::error(
        "race-ask",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow?",
    );
    let mut ask_text = "allow?".to_string();
    RepeatObservation::for_agent_call("race-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut ask, &mut ask_text, start);
    let tok = ask_token_of(&ask);

    let mut write_resp = Response::success("unrelated-write", json!({}));
    let mut write_text = "wrote".to_string();
    RepeatObservation::for_agent_call(
        "race-sess",
        "write",
        &json!({"path": "other.txt"}),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut write_resp,
        &mut write_text,
        start + Duration::from_secs(2),
    );
    ctx.repeat_breaker().clear_completed_history("race-sess");

    // 2) Settle the pending ask as approved at t=5 -> count becomes 1.
    let mut ok1 = Response::success("race-ok-1", json!({"content": "v1"}));
    let mut ok1_text = "v1".to_string();
    RepeatObservation::for_agent_call(
        "race-sess",
        "read",
        &with_ask_token(&args, &tok),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut ok1,
        &mut ok1_text,
        start + Duration::from_secs(5),
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("race-sess")
            .copied(),
        Some(1)
    );

    // 3) Replaying the same retry with the already-settled token AND racing a
    // late denial settlement for that same token must both be no-ops (count stays 1).
    let mut ok2 = Response::success("race-ok-2", json!({"content": "v1"}));
    let mut ok2_text = "v1".to_string();
    RepeatObservation::for_agent_call(
        "race-sess",
        "read",
        &with_ask_token(&args, &tok),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut ok2,
        &mut ok2_text,
        start + Duration::from_secs(10),
    );
    let denial_output = aft_engine::repeat_state::RepeatOutput {
        text_hash: crate::response_finalize::repeat_breaker::output_hash("Permission denied"),
        attachment_hash: None,
    };
    assert!(ctx
        .repeat_breaker()
        .settle_permission_denial_at(
            "race-sess",
            &tok,
            denial_output,
            start + Duration::from_secs(12),
        )
        .is_none());
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("race-sess")
            .copied(),
        Some(1),
        "replayed retry and late denial on an already-settled token must leave count at 1"
    );
}

#[test]
fn duplicate_denial_settlement_and_forged_tokens_are_noops() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"path": "/outside/secret.txt"});
    let start = Instant::now();
    let denial_output = aft_engine::repeat_state::RepeatOutput {
        text_hash: crate::response_finalize::repeat_breaker::output_hash("Permission denied"),
        attachment_hash: None,
    };

    // Unknown/forged tokens never fabricate repeat observations.
    assert!(ctx
        .repeat_breaker()
        .settle_permission_denial_at("idempotent-sess", "forged-token", denial_output, start)
        .is_none());
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("idempotent-sess")
            .copied(),
        None
    );

    // A forged retry token passed on a fresh ask must be ignored and replaced
    // by a freshly minted engine token, never echoed back.
    let mut ask = Response::error(
        "forged-ask",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow?",
    );
    let mut text = "allow?".to_string();
    let forged_args = with_ask_token(&args, "forged-by-caller");
    RepeatObservation::for_agent_call("idempotent-sess", "read", &forged_args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut ask, &mut text, start);
    let minted = ask_token_of(&ask);
    assert_ne!(
        minted, "forged-by-caller",
        "unmatched caller-supplied ask token must never be adopted"
    );

    // Settling the minted token twice only counts once.
    assert!(ctx
        .repeat_breaker()
        .settle_permission_denial_at(
            "idempotent-sess",
            &minted,
            denial_output,
            start + Duration::from_secs(5),
        )
        .is_none());
    assert!(ctx
        .repeat_breaker()
        .settle_permission_denial_at(
            "idempotent-sess",
            &minted,
            denial_output,
            start + Duration::from_secs(10),
        )
        .is_none());
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("idempotent-sess")
            .copied(),
        Some(1),
        "replaying the same settled ask token must not double-count"
    );
}

#[test]
fn read_attachment_change_preserves_sibling_pending_ask_slot() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"path": "/outside/image.png"});
    let start = Instant::now();

    // Baseline completed read with attachment v1.
    let mut r1 = Response::success(
        "img-1",
        json!({"attachments": [{"kind": "image", "mime": "image/png", "data": "v1-bytes"}]}),
    );
    let mut r1_text = "image".to_string();
    RepeatObservation::for_agent_call("img-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut r1, &mut r1_text, start);

    // Sibling Call A is pending approval on the same key.
    let mut ask_a = Response::error(
        "img-ask-a",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow?",
    );
    let mut ask_a_text = "allow?".to_string();
    RepeatObservation::for_agent_call("img-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(
            &ctx,
            &mut ask_a,
            &mut ask_a_text,
            start + Duration::from_secs(5),
        );
    let tok_a = ask_token_of(&ask_a);

    // Sibling Call B finishes with a changed attachment (v2): this resets
    // completed read history (dropping r1) but MUST preserve Call A's pending slot.
    let mut r2 = Response::success(
        "img-2",
        json!({"attachments": [{"kind": "image", "mime": "image/png", "data": "v2-bytes"}]}),
    );
    let mut r2_text = "image".to_string();
    RepeatObservation::for_agent_call("img-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut r2, &mut r2_text, start + Duration::from_secs(10));

    // Call A is then approved and retries with tok_a — it must still find and
    // consume its own pending slot rather than leaking an extra entry.
    let mut ok_a = Response::success(
        "img-ok-a",
        json!({"attachments": [{"kind": "image", "mime": "image/png", "data": "v2-bytes"}]}),
    );
    let mut ok_a_text = "image".to_string();
    RepeatObservation::for_agent_call(
        "img-sess",
        "read",
        &with_ask_token(&args, &tok_a),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut ok_a,
        &mut ok_a_text,
        start + Duration::from_secs(15),
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("img-sess")
            .copied(),
        Some(2),
        "only r2 and ok_a should remain after r1 was cleared and tok_a was consumed"
    );
}

#[test]
fn multi_round_ask_rotates_token_so_stale_first_round_denial_cannot_settle_second_prompt() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"query": "needle", "path": "/outside/workspace"});
    let start = Instant::now();

    // Round 1 asks for Grant A -> token_1.
    let mut ask_a = Response::error(
        "rot-ask-a",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow A?",
    );
    let mut text_a = "allow A?".to_string();
    RepeatObservation::for_agent_call("rot-sess", "aft_search", &args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut ask_a, &mut text_a, start);
    let tok_a = ask_token_of(&ask_a);

    // Round 2 retries with tok_a and asks for Grant B -> must rotate to a fresh tok_b.
    let mut ask_b = Response::error(
        "rot-ask-b",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow B?",
    );
    let mut text_b = "allow B?".to_string();
    let retry_args = json!({
        "query": "needle",
        "path": "/outside/workspace",
        "permissions_granted": ["outside:grant-a"],
        crate::run_tool_call::REPEAT_ASK_TOKEN_FIELD: tok_a,
    });
    RepeatObservation::for_agent_call("rot-sess", "aft_search", &retry_args, false, false, false)
        .unwrap()
        .observe_at(
            &ctx,
            &mut ask_b,
            &mut text_b,
            start + Duration::from_secs(5),
        );
    let tok_b = ask_token_of(&ask_b);
    assert_ne!(
        tok_a, tok_b,
        "a second-round ask must mint a fresh token so round-1 responses cannot settle round 2"
    );

    // A stale/late denial carrying round 1's tok_a MUST be a no-op and leave
    // round 2's tok_b live.
    let denial_output = aft_engine::repeat_state::RepeatOutput {
        text_hash: crate::response_finalize::repeat_breaker::output_hash("Permission denied"),
        attachment_hash: None,
    };
    assert!(ctx
        .repeat_breaker()
        .settle_permission_denial_at(
            "rot-sess",
            &tok_a,
            denial_output,
            start + Duration::from_secs(6),
        )
        .is_none());
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("rot-sess")
            .copied(),
        None,
        "stale round-1 denial must not record an observation or consume round 2"
    );

    // Now the real round-2 denial carrying tok_b settles exactly once.
    assert!(ctx
        .repeat_breaker()
        .settle_permission_denial_at(
            "rot-sess",
            &tok_b,
            denial_output,
            start + Duration::from_secs(7),
        )
        .is_none());
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("rot-sess")
            .copied(),
        Some(1),
        "round 2's own denial must still settle cleanly after stale round-1 denial was ignored"
    );
}

#[test]
fn approved_shell_command_reporting_file_changes_retires_its_pending_ask() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let bash_args = json!({"command": "touch a.txt"});
    let start = Instant::now();

    // Seed prior read history so we also verify history clears.
    let mut read_resp = Response::success("pre-read", json!({"content": "v1"}));
    let mut read_text = "v1".to_string();
    RepeatObservation::for_agent_call(
        "shell-fc-sess",
        "read",
        &json!({"path": "a.txt"}),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(&ctx, &mut read_resp, &mut read_text, start);

    // Shell command asks for permission -> pending ask token minted.
    let mut ask = Response::error(
        "shell-fc-ask",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow shell?",
    );
    let mut ask_text = "allow shell?".to_string();
    RepeatObservation::for_agent_call("shell-fc-sess", "bash", &bash_args, false, false, false)
        .unwrap()
        .observe_at(
            &ctx,
            &mut ask,
            &mut ask_text,
            start + Duration::from_secs(2),
        );
    let tok = ask_token_of(&ask);

    // Approved retry runs and reports changed files.
    let mut ok = Response::success(
        "shell-fc-ok",
        json!({
            "exit_code": 0,
            "_bash_changed_files": {"files": [{"path": "a.txt", "status": "created"}]}
        }),
    );
    let mut ok_text = "ok".to_string();
    let retry_args = with_ask_token(&bash_args, &tok);
    RepeatObservation::for_agent_call("shell-fc-sess", "bash", &retry_args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut ok, &mut ok_text, start + Duration::from_secs(5));

    // Completed history was cleared, AND a late denial for `tok` MUST be a no-op
    // because the file-changing retry retired its own pending ask.
    let denial_output = aft_engine::repeat_state::RepeatOutput {
        text_hash: crate::response_finalize::repeat_breaker::output_hash("Permission denied"),
        attachment_hash: None,
    };
    assert!(ctx
        .repeat_breaker()
        .settle_permission_denial_at(
            "shell-fc-sess",
            &tok,
            denial_output,
            start + Duration::from_secs(8),
        )
        .is_none());
    // Also verify that a file-changing shell command NEVER retires another
    // call's pending ask — even if a forged or stale token from another key is
    // passed, only `(key, token)` matching the command itself is retired.
    let other_args = json!({"path": "/outside/sibling.txt"});
    let mut other_ask = Response::error(
        "other-ask",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow sibling?",
    );
    let mut other_ask_text = "allow sibling?".to_string();
    RepeatObservation::for_agent_call("shell-fc-sess", "read", &other_args, false, false, false)
        .unwrap()
        .observe_at(
            &ctx,
            &mut other_ask,
            &mut other_ask_text,
            start + Duration::from_secs(10),
        );
    let other_tok = ask_token_of(&other_ask);

    // Run a file-changing shell command that mistakenly carries `other_tok`
    // (or runs while `other_tok` is pending for a different call).
    let mut fc_with_other = Response::success(
        "shell-fc-other",
        json!({
            "exit_code": 0,
            "_bash_changed_files": {"files": [{"path": "b.txt", "status": "created"}]}
        }),
    );
    let mut fc_with_other_text = "ok".to_string();
    RepeatObservation::for_agent_call(
        "shell-fc-sess",
        "bash",
        &with_ask_token(&json!({"command": "touch b.txt"}), &other_tok),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut fc_with_other,
        &mut fc_with_other_text,
        start + Duration::from_secs(12),
    );

    // The sibling call's pending ask MUST still be alive and settle cleanly.
    assert!(ctx
        .repeat_breaker()
        .settle_permission_denial_at(
            "shell-fc-sess",
            &other_tok,
            denial_output,
            start + Duration::from_secs(14),
        )
        .is_none());
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("shell-fc-sess")
            .copied(),
        Some(1),
        "another call's pending ask must survive a file-changing shell command and settle normally"
    );
}

#[test]
fn minted_repeat_ask_tokens_include_process_instance_nonce() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"path": "/outside/nonce-check.txt"});
    let start = Instant::now();

    let mut ask = Response::error(
        "nonce-ask",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "allow?",
    );
    let mut text = "allow?".to_string();
    RepeatObservation::for_agent_call("nonce-sess", "read", &args, false, false, false)
        .unwrap()
        .observe_at(&ctx, &mut ask, &mut text, start);
    let tok = ask_token_of(&ask);
    let parts: Vec<&str> = tok.split(':').collect();
    assert_eq!(
        parts.len(),
        3,
        "ask token must carry a per-instance nonce (`ask:<nonce>:<seq>`), got {tok}"
    );
    assert_eq!(parts[0], "ask");
    assert!(!parts[1].is_empty(), "instance nonce must be non-empty");
    assert!(
        parts[2].parse::<u64>().is_ok(),
        "sequence suffix must be numeric, got {tok}"
    );
    // A pre-restart bare token `ask:1` cannot settle the post-restart ask.
    let denial_output = aft_engine::repeat_state::RepeatOutput {
        text_hash: crate::response_finalize::repeat_breaker::output_hash("Permission denied"),
        attachment_hash: None,
    };
    assert!(ctx
        .repeat_breaker()
        .settle_permission_denial_at(
            "nonce-sess",
            "ask:1",
            denial_output,
            start + Duration::from_secs(1),
        )
        .is_none());
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("nonce-sess")
            .copied(),
        None,
        "a stale token from a previous process must not settle a live ask"
    );
}

#[test]
fn permission_denied_still_counts_toward_repeat_breaker() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"path": "/outside/secret.txt"});
    let start = Instant::now();
    let notices = Arc::new(RepeatNotices::default());

    for idx in 0..3_u64 {
        let mut denied = Response::error(
            format!("deny-{idx}"),
            "permission_denied",
            "user rejected access",
        );
        denied.notices.route = Some(notices.clone());
        let mut text = "user rejected access".to_string();
        RepeatObservation::for_agent_call("deny-sess", "read", &args, false, false, false)
            .unwrap()
            .observe_at(
                &ctx,
                &mut denied,
                &mut text,
                start + Duration::from_secs(idx * 20),
            );
    }

    assert_eq!(
        *notices.0.lock().unwrap(),
        vec![Some(crate::response_finalize::IDENTICAL)],
        "terminal permission_denied replies must still trigger the repeat breaker"
    );
}

#[test]
fn permission_ask_on_mutation_does_not_reset_read_history_unless_partially_mutated() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let read_args = json!({"path": "src/app.rs"});
    let start = Instant::now();

    // Record 2 reads of src/app.rs.
    for (idx, offset) in [(0, 0_u64), (1, 20_u64)] {
        let mut ok = Response::success(format!("r-{idx}"), json!({}));
        let mut text = "same file".to_string();
        RepeatObservation::for_agent_call("mut-sess", "read", &read_args, false, false, false)
            .unwrap()
            .observe_at(
                &ctx,
                &mut ok,
                &mut text,
                start + Duration::from_secs(offset),
            );
    }

    // An unexecuted write ask must NOT clear prior read history.
    let mut write_ask = Response::error(
        "w-ask",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "approval required",
    );
    let mut ask_text = "approval required".to_string();
    RepeatObservation::for_agent_call(
        "mut-sess",
        "write",
        &json!({"path": "/outside/out.txt", "content": "x"}),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut write_ask,
        &mut ask_text,
        start + Duration::from_secs(30),
    );

    // The 3rd read still sees the prior 2 reads and fires.
    let notices = Arc::new(RepeatNotices::default());
    let mut third_read = Response::success("r-2", json!({}));
    third_read.notices.route = Some(notices.clone());
    let mut text = "same file".to_string();
    RepeatObservation::for_agent_call("mut-sess", "read", &read_args, false, false, false)
        .unwrap()
        .observe_at(
            &ctx,
            &mut third_read,
            &mut text,
            start + Duration::from_secs(40),
        );
    assert_eq!(
        *notices.0.lock().unwrap(),
        vec![Some(crate::response_finalize::IDENTICAL)]
    );

    // By contrast, a batch delete that already deleted files before hitting a
    // permission ask MUST reset prior read history.
    let mut partial_delete_ask = Response::error_with_data(
        "d-ask",
        crate::protocol::ERROR_PERMISSION_REQUIRED,
        "approval required for second target",
        json!({
            "complete": false,
            "deleted": [{"file": "a.txt", "deleted": true}],
        }),
    );
    let mut del_text = "approval required".to_string();
    RepeatObservation::for_agent_call(
        "mut-sess",
        "delete",
        &json!({"files": ["a.txt", "/outside/b.txt"]}),
        false,
        false,
        false,
    )
    .unwrap()
    .observe_at(
        &ctx,
        &mut partial_delete_ask,
        &mut del_text,
        start + Duration::from_secs(50),
    );
    assert!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker()).is_empty(),
        "partial batch delete before permission ask must still reset read history"
    );
}

#[test]
fn run_tool_call_with_permission_retry_does_not_fire_early() {
    let temp = tempfile::tempdir().unwrap();
    let config = crate::config::Config {
        project_root: Some(temp.path().to_owned()),
        storage_dir: Some(temp.path().join("storage")),
        ..Default::default()
    };
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    let args = json!({"path": "/outside/secret.txt"});
    let fmt = crate::subc_format::FormatContext::from_tool_call("read", &args, temp.path());
    let tool_ctx = ToolCallContext {
        project_root: temp.path().to_path_buf(),
        request_id: "runner-perm-req".to_string(),
        session_id: Some("runner-perm-sess".to_string()),
        ..Default::default()
    };

    // Simulate a host retry cycle: first dispatch returns permission_required,
    // second dispatch returns the real read result.
    let dispatch_ask = |req: RawRequest, _app_ctx: &AppContext| {
        Response::error(
            req.id,
            crate::protocol::ERROR_PERMISSION_REQUIRED,
            "approval required",
        )
    };
    let dispatch_ok = |req: RawRequest, _app_ctx: &AppContext| {
        Response::success(req.id, json!({"content": "secret body", "total_lines": 1}))
    };

    let ask_outcome = run_tool_call(
        "read",
        args.clone(),
        &fmt,
        &tool_ctx,
        &ctx,
        &dispatch_ask,
        None,
        None,
    );
    let ask_token = match ask_outcome {
        ToolCallOutcome::Unary(result) => ask_token_of(&result.response),
    };
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("runner-perm-sess")
            .copied(),
        None,
        "initial pending permission_required must not count as a completed observation before settlement"
    );

    let _ = run_tool_call(
        "read",
        with_ask_token(&args, &ask_token),
        &fmt,
        &tool_ctx,
        &ctx,
        &dispatch_ok,
        None,
        None,
    );
    assert_eq!(
        aft_engine::test_bridge::search_misc::session_call_counts(ctx.repeat_breaker())
            .get("runner-perm-sess")
            .copied(),
        Some(1),
        "granted retry replaces the provisional ask so total count stays 1, not 2"
    );
}
