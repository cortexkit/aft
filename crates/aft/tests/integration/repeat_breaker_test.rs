use std::path::Path;
use std::time::{Duration, Instant};

use aft::response_finalize::append_repeat_breaker_reminder;
use aft::response_finalize::repeat_breaker::{output_hash, RepeatBreaker, RepeatCall};
use serde_json::{json, Value};

use crate::test_helpers::{hold_bash_until_release_command, AftProcess, ReleaseOnDrop};

const SESSION: &str = "repeat-breaker-session";
const TOOL: &str = "bash";
const STABLE_OUTPUT: &str = "still waiting";
const IDENTICAL_DIAGNOSIS: &str = "This call has returned the same output several times in a row; it is not returning anything new.";
pub(super) const DESCRIPTIONS: [&str; 3] = ["first poll", "second poll", "third poll"];

pub(super) fn transport_fixture_arguments(root: &Path, description: &str) -> Value {
    json!({
        "pattern": "*.repeat-fixture",
        "path": root,
        "description": description,
    })
}

fn ndjson_glob_response_timeout(call_index: usize) -> Duration {
    // The first request after configure waits for the database to open and
    // session state to replay. Later glob calls reuse that initialization.
    Duration::from_secs(if call_index == 0 { 30 } else { 5 })
}

/// File the rewritten-grep fixtures search; one line matches the needle.
pub(super) const REWRITE_FIXTURE_FILE: &str = "historian.repeat-fixture";

pub(super) fn write_rewritten_grep_fixture(root: &Path) {
    std::fs::write(
        root.join(REWRITE_FIXTURE_FILE),
        "historian response dumped\n",
    )
    .expect("write rewritten grep fixture");
}

/// A bash call that AFT answers with its grep tool instead of running a shell
/// (the bash rewrite), so these fixtures exercise the path where the reply is
/// produced without a spawned process. Only the description varies, as it does
/// when a model repeats a command.
pub(super) fn rewritten_bash_grep_arguments(description: &str) -> Value {
    json!({
        "command": format!("grep -rn \"historian response dumped\" {REWRITE_FIXTURE_FILE}"),
        "description": description,
    })
}

/// The rewritten grep renders a match summary; a native shell grep does not.
pub(super) fn assert_answered_by_rewrite(text: &str) {
    assert!(
        text.contains("Found 1 match"),
        "bash grep must be answered by the rewrite: {text:?}"
    );
}

const REPEAT_FOREGROUND_WAIT_MS: u64 = 4_000;
pub(super) const FINISHED_MARKER: &str = "repeat-native-finished";

/// A native command whose foreground reply waits for its result.
pub(super) fn finished_bash_arguments(description: &str) -> Value {
    json!({
        "command": format!("printf '{FINISHED_MARKER}\\n'"),
        "block_to_completion": true,
        "description": description,
    })
}

/// The test releases the command only after receiving its promotion reply.
pub(super) fn promoted_bash_arguments(description: &str, release: &Path) -> Value {
    json!({
        "command": hold_bash_until_release_command(&release.with_extension("started"), release, "repeat-native-promoted"),
        "description": description,
        "timeout": 120_000,
    })
}

/// Rounds 1 and 2 carry no reminder and round 3 warns without escalating.
pub(super) fn assert_third_call_steers(label: &str, texts: &[String], identical: bool) {
    assert_eq!(texts.len(), 3, "{label}: {texts:?}");
    for (index, text) in texts.iter().take(2).enumerate() {
        assert!(
            !text.contains("<system-reminder>"),
            "{label} call {index} must not steer: {text:?}"
        );
    }
    let expected = if identical {
        IDENTICAL_DIAGNOSIS
    } else {
        "This is the 3rd call with the same arguments"
    };
    assert!(
        texts[2].contains(expected),
        "{label} third call must steer with {expected:?}: {:?}",
        texts[2]
    );
    assert!(!texts[2].contains("no further"), "{label}: {texts:?}");
}

pub(super) fn assert_finished_in_foreground(text: &str) {
    assert!(
        text.contains(FINISHED_MARKER) && !text.contains("promoted to background"),
        "quick bash must finish inside the foreground wait: {text:?}"
    );
}

pub(super) fn assert_promoted(text: &str) {
    assert!(
        text.contains("promoted to background"),
        "slow bash must be promoted to the background: {text:?}"
    );
}

pub(super) fn assert_transport_repeat_sequence(texts: &[String]) {
    assert_transport_repeat_sequence_with_diagnostics(texts, String::new);
}

/// Collect extra state only after an assertion fails, so diagnostics cannot
/// introduce a new prerequisite for a successful transport fixture.
pub(super) fn assert_transport_repeat_sequence_with_diagnostics(
    texts: &[String],
    extra_diagnostics: impl Fn() -> String,
) {
    let diagnostics = || format!("all tool replies: {texts:#?}\n{}", extra_diagnostics());
    assert_eq!(texts.len(), 3, "{}", diagnostics());
    assert!(
        !texts[0].contains("<system-reminder>"),
        "first call: {}",
        diagnostics()
    );
    assert!(
        !texts[1].contains("<system-reminder>"),
        "second call: {}",
        diagnostics()
    );
    assert!(
        texts[2].contains(IDENTICAL_DIAGNOSIS),
        "third call: {}",
        diagnostics()
    );
    assert!(
        texts[2].contains("use a background task with a watch"),
        "third call watch advice: {}",
        diagnostics()
    );
    assert!(
        texts[2].contains("end the turn"),
        "third call end-turn advice: {}",
        diagnostics()
    );
    assert!(
        !texts[2].contains("no further"),
        "third call must not escalate: {}",
        diagnostics()
    );
}

#[test]
fn repeat_breaker_transport_diagnostics_only_run_on_failure() {
    let mut texts = vec![
        "first reply".to_string(),
        "second reply".to_string(),
        format!("{IDENTICAL_DIAGNOSIS} If you are waiting, use a background task with a watch and end the turn."),
    ];
    assert_transport_repeat_sequence_with_diagnostics(&texts, || {
        panic!("a passing fixture must not collect diagnostics")
    });

    texts[2] = "This is the 3rd call with the same arguments; output is drifting".to_string();
    let failure = std::panic::catch_unwind(|| {
        assert_transport_repeat_sequence_with_diagnostics(&texts, || {
            "recorded output hashes: [11, 22, 22]".to_string()
        });
    })
    .expect_err("a drifting reply must still fail the identical-output assertion");
    let message = failure.downcast_ref::<String>().expect("assertion message");
    for text in &texts {
        assert!(message.contains(text), "missing reply in {message:?}");
    }
    assert!(message.contains("recorded output hashes: [11, 22, 22]"));
}

fn observe_tool(
    breaker: &RepeatBreaker,
    tool: &str,
    input: &Value,
    output: &str,
    now: Instant,
) -> Option<String> {
    observe_tool_as(breaker, tool, input, output, now, false)
}

/// `worker_session` is the caller's role: a delegated worker gets its own
/// wording.
fn observe_tool_as(
    breaker: &RepeatBreaker,
    tool: &str,
    input: &Value,
    output: &str,
    now: Instant,
    worker_session: bool,
) -> Option<String> {
    let intervention = breaker.observe_at(
        SESSION,
        &RepeatCall::new(tool, input),
        output_hash(output),
        now,
    )?;
    let mut text = output.to_string();
    append_repeat_breaker_reminder(
        &mut text,
        SESSION,
        &intervention,
        worker_session,
        worker_session,
    );
    Some(text)
}

fn observe(breaker: &RepeatBreaker, input: &Value, output: &str, now: Instant) -> Option<String> {
    observe_tool(breaker, TOOL, input, output, now)
}

/// What a delegated worker must be told instead of ending its turn: a worker
/// that ends its turn has delivered its result and cannot be woken when the
/// task it waits on finishes.
fn assert_worker_wording(text: &str) {
    assert!(
        text.contains("wait with a watch on its background task"),
        "worker reminder must say to wait on the task: {text:?}"
    );
    assert!(
        !text.contains("end the turn") && !text.contains("turn must end"),
        "worker reminder must not tell it to end its turn: {text:?}"
    );
}

#[test]
fn repeat_breaker_words_its_reminder_for_a_worker() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let input = json!({ "command": "ci status" });
    let mut texts = Vec::new();
    for index in 0..6 {
        texts.push(observe_tool_as(
            &breaker,
            TOOL,
            &input,
            STABLE_OUTPUT,
            start + Duration::from_secs(index * 16),
            true,
        ));
    }
    let third = texts[2].clone().expect("third identical call must steer");
    assert!(third.contains(IDENTICAL_DIAGNOSIS));
    assert_worker_wording(&third);
    let sixth = texts[5]
        .clone()
        .expect("sixth identical call must escalate");
    assert!(sixth.contains("Stop now: make no further call with these arguments"));
    assert_worker_wording(&sixth);
}

#[test]
fn repeat_breaker_ndjson_carries_the_worker_role_on_tool_call_and_raw_bash() {
    // The plugins attach `worker_session: true` next to `session_id` on every
    // request from a delegated worker: inside the `tool_call` envelope, and at
    // the top level of a raw `bash` request (whose own arguments are nested
    // under `params`).
    let project = tempfile::tempdir().expect("worker repeat project");
    std::fs::write(project.path().join("stable.repeat-fixture"), "stable")
        .expect("write repeat fixture");
    let mut aft = AftProcess::spawn();
    aft.configure(project.path());
    let mut tool_texts = Vec::new();
    let mut bash_texts = Vec::new();

    for (index, description) in DESCRIPTIONS.into_iter().enumerate() {
        let response = aft.send_with_timeout(
            &serde_json::to_string(&json!({
                "id": format!("worker-tool-call-{index}"),
                "command": "tool_call",
                "session_id": SESSION,
                "worker_session": true,
                "name": "glob",
                "arguments": transport_fixture_arguments(project.path(), description),
            }))
            .expect("serialize worker tool call"),
            ndjson_glob_response_timeout(index),
        );
        tool_texts.push(response["text"].as_str().unwrap_or_default().to_string());

        let mut params = finished_bash_arguments(description);
        let object = params.as_object_mut().expect("bash arguments object");
        object.insert("workdir".to_string(), json!(project.path()));
        object.insert("foreground_orchestrate".to_string(), json!(true));
        let response = aft.send_with_timeout(
            &serde_json::to_string(&json!({
                "id": format!("worker-raw-bash-{index}"),
                "command": "bash",
                // Bash may change files and resets same-session glob repeat
                // counts. Separate sessions let both wording probes reach
                // their third identical call independently.
                "session_id": format!("{SESSION}-bash"),
                "worker_session": true,
                "params": params,
            }))
            .expect("serialize worker raw bash"),
            Duration::from_secs(20),
        );
        assert_eq!(response["success"], true, "worker raw bash: {response:?}");
        let output = response["output"]
            .as_str()
            .unwrap_or_else(|| panic!("worker raw bash response missing output: {response:?}"));
        assert_finished_in_foreground(output);
        bash_texts.push(output.to_string());
        if index < 2 {
            std::thread::sleep(Duration::from_secs(16));
        }
    }

    assert_third_call_steers("worker tool_call", &tool_texts, true);
    assert_worker_wording(&tool_texts[2]);
    assert_third_call_steers("worker raw bash", &bash_texts, true);
    assert_worker_wording(&bash_texts[2]);
    assert!(aft.shutdown().success());
}

#[test]
fn repeat_breaker_fires_on_third_identical_call_after_thirty_seconds() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let input = json!({ "command": "ci status" });

    assert!(observe(&breaker, &input, STABLE_OUTPUT, start).is_none());
    assert!(observe(
        &breaker,
        &input,
        STABLE_OUTPUT,
        start + Duration::from_secs(15),
    )
    .is_none());
    let third = observe(
        &breaker,
        &input,
        STABLE_OUTPUT,
        start + Duration::from_secs(42),
    )
    .expect("third identical call spanning at least 30 seconds must steer");

    assert!(third.contains(IDENTICAL_DIAGNOSIS));
    assert!(third.contains("use a background task with a watch"));
    assert!(third.contains("end the turn"));
}

#[test]
fn repeat_breaker_uses_semantic_key_ignoring_description() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();

    for (index, description) in ["first label", "different label", "third label"]
        .into_iter()
        .enumerate()
    {
        let result = observe(
            &breaker,
            &json!({ "command": "ci status", "description": description }),
            STABLE_OUTPUT,
            start + Duration::from_secs(index as u64 * 16),
        );
        if index < 2 {
            assert!(result.is_none());
        } else {
            assert!(result
                .expect("description changes must not reset the semantic run")
                .contains(IDENTICAL_DIAGNOSIS));
        }
    }
}

#[test]
fn repeat_breaker_steers_when_output_drifts() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let input = json!({ "command": "ci status" });
    let mut third = None;

    for (index, output) in ["queued at 10:00", "running at 10:01", "running at 10:02"]
        .into_iter()
        .enumerate()
    {
        third = observe(
            &breaker,
            &input,
            output,
            start + Duration::from_secs(index as u64 * 16),
        );
    }

    let third = third.expect("same arguments must steer even when output changes");
    assert!(third.contains("3rd call with the same arguments"));
    assert!(third.contains("output is drifting"));
    assert!(third.contains("use a background task with a watch"));
}

#[test]
fn repeat_breaker_steers_both_keys_in_interleaved_timestamp_polling() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let bash_input = json!({
        "command": "cat X | cut -c1-200; date -u +%H:%MZ",
    });
    let status_input = json!({ "taskId": "bash-2026-09-17" });
    let mut third_bash = None;
    let mut third_status = None;

    for round in 0..3 {
        third_bash = observe_tool(
            &breaker,
            "bash",
            &bash_input,
            &format!("task stdout\n10:0{round}Z"),
            start + Duration::from_secs(round * 16),
        );
        third_status = observe_tool(
            &breaker,
            "bash_status",
            &status_input,
            &format!("task still running at 10:0{round}Z"),
            start + Duration::from_secs(round * 16 + 1),
        );
        if round < 2 {
            assert!(third_bash.is_none());
            assert!(third_status.is_none());
        }
    }

    let third_bash = third_bash.expect("third interleaved bash call must steer");
    assert!(third_bash.contains("3rd call with the same arguments"));
    assert!(third_bash.contains("output is drifting"));
    let third_status = third_status.expect("third interleaved bash_status call must steer");
    assert!(third_status.contains("3rd call with the same arguments"));
    assert!(third_status.contains("output is drifting"));
}

#[test]
fn repeat_breaker_steers_third_a_across_three_alternating_keys() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let inputs = [
        json!({ "command": "A" }),
        json!({ "command": "B" }),
        json!({ "command": "C" }),
    ];
    let sequence = [0, 1, 2, 0, 1, 2, 0];
    let mut seventh = None;

    for (index, input_index) in sequence.into_iter().enumerate() {
        seventh = observe(
            &breaker,
            &inputs[input_index],
            STABLE_OUTPUT,
            start + Duration::from_secs(index as u64 * 6),
        );
        if index < 6 {
            assert!(seventh.is_none());
        }
    }

    let seventh = seventh.expect("third A must steer despite B and C calls between repeats");
    assert!(seventh.contains(IDENTICAL_DIAGNOSIS));
}

#[test]
fn repeat_breaker_never_steers_restores_separated_by_edits() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let restore = json!({ "op": "restore", "name": "provider-quota-preflight-green" });

    for round in 0..3 {
        assert!(observe_tool(
            &breaker,
            "edit",
            &json!({ "path": "src/quota.rs", "edits": [{ "oldString": "green", "newString": format!("red-{round}") }] }),
            "edited one file",
            start + Duration::from_secs(round * 20),
        )
        .is_none(), "edit round {round} must not steer");
        assert!(
            observe_tool(
                &breaker,
                "aft_safety",
                &restore,
                "restored one file",
                start + Duration::from_secs(round * 20 + 1),
            )
            .is_none(),
            "restore round {round} must not steer"
        );
    }
}

#[test]
fn repeat_breaker_mutation_resets_read_observations() {
    let start = Instant::now();
    let read = json!({ "path": "src/quota.rs" });
    for (mutator, arguments) in mutating_calls().into_iter().chain([
        ("bash", json!({ "command": "touch src/quota.rs" })),
        (
            "powershell",
            json!({ "command": "Set-Content src/quota.rs green" }),
        ),
    ]) {
        let breaker = RepeatBreaker::default();
        for (tool, input, seconds) in [
            ("read", read.clone(), 0),
            (mutator, arguments, 10),
            ("read", read.clone(), 20),
            ("read", read.clone(), 40),
        ] {
            assert!(
                observe_tool(
                    &breaker,
                    tool,
                    &input,
                    STABLE_OUTPUT,
                    start + Duration::from_secs(seconds),
                )
                .is_none(),
                "{mutator}: {tool} at {seconds}s must not steer"
            );
        }
        let third = observe_tool(
            &breaker,
            "read",
            &read,
            STABLE_OUTPUT,
            start + Duration::from_secs(60),
        )
        .expect("three reads after the mutation must still steer");
        assert!(third.contains(IDENTICAL_DIAGNOSIS));
    }
}

fn mutating_calls() -> Vec<(&'static str, Value)> {
    vec![
        (
            "write",
            json!({ "path": "src/quota.rs", "content": "green" }),
        ),
        (
            "edit",
            json!({ "path": "src/quota.rs", "edits": [{ "oldString": "green", "newString": "red" }] }),
        ),
        (
            "apply_patch",
            json!({ "patchText": "*** Begin Patch\n*** Delete File: src/quota.rs\n*** End Patch" }),
        ),
        ("delete", json!({ "files": ["src/quota.rs"] })),
        ("aft_delete", json!({ "files": ["src/quota.rs"] })),
        (
            "move",
            json!({ "path": "src/quota.rs", "destination": "src/quota-old.rs" }),
        ),
        (
            "aft_move",
            json!({ "path": "src/quota.rs", "destination": "src/quota-old.rs" }),
        ),
        ("safety", json!({ "op": "restore", "name": "green" })),
        (
            "aft_safety",
            json!({ "op": "undo", "path": "src/quota.rs" }),
        ),
        ("aft_safety", json!({ "op": "checkpoint", "name": "green" })),
        (
            "ast_replace",
            json!({ "pattern": "green", "rewrite": "red", "lang": "rust" }),
        ),
        (
            "ast_grep_replace",
            json!({ "pattern": "green", "rewrite": "red", "lang": "rust", "dryRun": false }),
        ),
        ("bash_kill", json!({ "taskId": "task-1" })),
        (
            "bash_write",
            json!({ "taskId": "task-1", "input": "hello" }),
        ),
    ]
}

#[test]
fn repeat_breaker_never_steers_mutating_calls() {
    let start = Instant::now();
    for (tool, input) in mutating_calls() {
        let breaker = RepeatBreaker::default();
        for seconds in [0, 20, 40] {
            assert!(
                observe_tool(
                    &breaker,
                    tool,
                    &input,
                    STABLE_OUTPUT,
                    start + Duration::from_secs(seconds),
                )
                .is_none(),
                "{tool} {input} at {seconds}s must never steer"
            );
        }
    }
}

#[test]
fn repeat_breaker_still_steers_read_only_calls() {
    let start = Instant::now();
    for (tool, input) in [
        ("read", json!({ "path": "src/quota.rs" })),
        ("grep", json!({ "pattern": "green" })),
        ("aft_search", json!({ "query": "green" })),
        ("safety", json!({ "op": "history", "path": "src/quota.rs" })),
        ("aft_safety", json!({ "op": "list" })),
        (
            "ast_replace",
            json!({ "pattern": "green", "rewrite": "red", "lang": "rust", "dryRun": true }),
        ),
        (
            "ast_grep_replace",
            json!({ "pattern": "green", "rewrite": "red", "lang": "rust", "dryRun": true }),
        ),
    ] {
        let breaker = RepeatBreaker::default();
        for seconds in [0, 20] {
            assert!(observe_tool(
                &breaker,
                tool,
                &input,
                STABLE_OUTPUT,
                start + Duration::from_secs(seconds)
            )
            .is_none());
        }
        let third = observe_tool(
            &breaker,
            tool,
            &input,
            STABLE_OUTPUT,
            start + Duration::from_secs(40),
        )
        .unwrap_or_else(|| panic!("{tool} {input}: unchanged read-only calls must steer"));
        assert!(third.contains(IDENTICAL_DIAGNOSIS));
    }
}

#[test]
fn repeat_breaker_mutations_only_reset_the_calling_session() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let read = RepeatCall::new("read", &json!({ "path": "src/quota.rs" }));
    for seconds in [0, 20] {
        assert!(breaker
            .observe_at(
                SESSION,
                &read,
                output_hash(STABLE_OUTPUT),
                start + Duration::from_secs(seconds)
            )
            .is_none());
    }
    breaker.observe_at(
        "other-session",
        &RepeatCall::new(
            "write",
            &json!({ "path": "src/quota.rs", "content": "red" }),
        ),
        output_hash("written"),
        start + Duration::from_secs(30),
    );
    let third = breaker
        .observe_at(
            SESSION,
            &read,
            output_hash(STABLE_OUTPUT),
            start + Duration::from_secs(40),
        )
        .expect("another session's mutation must not reset this session");
    assert_eq!(third.count, 3);
}

#[test]
fn repeat_breaker_varying_sleep_commands_do_not_hide_task_polling() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let mut third = None;
    for round in 0..3 {
        assert!(observe_tool(
            &breaker,
            "bash",
            &json!({ "command": format!("sleep {}", round + 1) }),
            "",
            start + Duration::from_secs(round * 20),
        )
        .is_none());
        third = observe_tool(
            &breaker,
            "bash_status",
            &json!({ "taskId": "task-1" }),
            "task still running",
            start + Duration::from_secs(round * 20 + 1),
        );
        if round < 2 {
            assert!(third.is_none());
        }
    }
    assert!(third
        .expect("interleaved sleep commands must not hide status polling")
        .contains(IDENTICAL_DIAGNOSIS));
}

#[test]
fn repeat_breaker_does_not_group_sequential_reads_of_different_files() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();

    for index in 0..6 {
        assert!(observe_tool(
            &breaker,
            "read",
            &json!({ "path": format!("src/file-{index}.rs") }),
            STABLE_OUTPUT,
            start + Duration::from_secs(index * 10),
        )
        .is_none());
    }
}

#[test]
fn repeat_breaker_groups_execution_knob_changes_under_one_semantic_key() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let mut third = None;

    for (index, timeout) in [1_000, 2_000, 3_000].into_iter().enumerate() {
        third = observe(
            &breaker,
            &json!({ "command": "ci status", "timeout": timeout }),
            STABLE_OUTPUT,
            start + Duration::from_secs(index as u64 * 16),
        );
        if index < 2 {
            assert!(third.is_none());
        }
    }

    assert!(third
        .expect("execution-knob changes must not split the bash command key")
        .contains(IDENTICAL_DIAGNOSIS));
}

#[test]
fn repeat_breaker_requires_wall_clock_span() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let input = json!({ "command": "ci status" });

    for seconds in [0, 2, 5] {
        assert!(observe(
            &breaker,
            &input,
            STABLE_OUTPUT,
            start + Duration::from_secs(seconds),
        )
        .is_none());
    }
    let fourth = observe(
        &breaker,
        &input,
        STABLE_OUTPUT,
        start + Duration::from_secs(30),
    )
    .expect("fourth call at 30 seconds must steer");
    assert!(fourth.contains(IDENTICAL_DIAGNOSIS));
}

#[test]
fn repeat_breaker_tracks_a_key_across_unrelated_calls() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let bash = json!({ "command": "ci status" });

    assert!(observe(&breaker, &bash, STABLE_OUTPUT, start).is_none());
    assert!(observe(
        &breaker,
        &bash,
        STABLE_OUTPUT,
        start + Duration::from_secs(15),
    )
    .is_none());
    assert!(observe_tool(
        &breaker,
        "glob",
        &json!({ "pattern": "*.rs" }),
        STABLE_OUTPUT,
        start + Duration::from_secs(31),
    )
    .is_none());
    let third = observe(
        &breaker,
        &bash,
        STABLE_OUTPUT,
        start + Duration::from_secs(62),
    )
    .expect("an unrelated tool must not reset the bash key");
    assert!(third.contains(IDENTICAL_DIAGNOSIS));
}

#[test]
fn repeat_breaker_expires_a_key_after_ten_minutes_idle() {
    let input = json!({ "command": "ci status" });
    let start = Instant::now();
    let expired = RepeatBreaker::default();

    assert!(observe(&expired, &input, STABLE_OUTPUT, start).is_none());
    assert!(observe(
        &expired,
        &input,
        STABLE_OUTPUT,
        start + Duration::from_secs(15),
    )
    .is_none());
    assert!(observe(
        &expired,
        &input,
        STABLE_OUTPUT,
        start + Duration::from_secs(15 + 10 * 60 + 1),
    )
    .is_none());

    let active = RepeatBreaker::default();
    assert!(observe(&active, &input, STABLE_OUTPUT, start).is_none());
    assert!(observe(
        &active,
        &input,
        STABLE_OUTPUT,
        start + Duration::from_secs(15),
    )
    .is_none());
    assert!(observe(
        &active,
        &input,
        STABLE_OUTPUT,
        start + Duration::from_secs(15 + 9 * 60),
    )
    .expect("a key idle for less than ten minutes must retain its count")
    .contains(IDENTICAL_DIAGNOSIS));
}

#[test]
fn repeat_breaker_evicts_the_oldest_of_sixty_five_live_keys() {
    let start = Instant::now();
    let oldest = json!({ "command": "oldest" });
    let retained = RepeatBreaker::default();

    assert!(observe(&retained, &oldest, STABLE_OUTPUT, start).is_none());
    assert!(observe(
        &retained,
        &oldest,
        STABLE_OUTPUT,
        start + Duration::from_secs(15),
    )
    .is_none());
    for index in 0..63 {
        assert!(observe(
            &retained,
            &json!({ "command": format!("retained-key-{index}") }),
            STABLE_OUTPUT,
            start + Duration::from_secs(16 + index),
        )
        .is_none());
    }
    assert!(observe(
        &retained,
        &oldest,
        STABLE_OUTPUT,
        start + Duration::from_secs(79),
    )
    .expect("the oldest of sixty-four keys must retain its count")
    .contains(IDENTICAL_DIAGNOSIS));

    let evicted = RepeatBreaker::default();
    assert!(observe(&evicted, &oldest, STABLE_OUTPUT, start).is_none());
    assert!(observe(
        &evicted,
        &oldest,
        STABLE_OUTPUT,
        start + Duration::from_secs(15),
    )
    .is_none());
    for index in 0..64 {
        assert!(observe(
            &evicted,
            &json!({ "command": format!("evicting-key-{index}") }),
            STABLE_OUTPUT,
            start + Duration::from_secs(16 + index),
        )
        .is_none());
    }
    assert!(observe(
        &evicted,
        &oldest,
        STABLE_OUTPUT,
        start + Duration::from_secs(80),
    )
    .is_none());
}

#[test]
fn repeat_breaker_discards_occurrences_beyond_the_record_cap() {
    let start = Instant::now();
    let oldest = json!({ "command": "oldest" });
    let filler = json!({ "command": "filler" });
    let retained = RepeatBreaker::default();

    assert!(observe(&retained, &oldest, STABLE_OUTPUT, start).is_none());
    assert!(observe(
        &retained,
        &oldest,
        STABLE_OUTPUT,
        start + Duration::from_secs(15),
    )
    .is_none());
    for index in 0..253 {
        let _ = observe(
            &retained,
            &filler,
            STABLE_OUTPUT,
            start + Duration::from_secs(16 + index),
        );
    }
    assert!(observe(
        &retained,
        &oldest,
        STABLE_OUTPUT,
        start + Duration::from_secs(269),
    )
    .expect("all three oldest-key calls fit in a 256-record ring")
    .contains(IDENTICAL_DIAGNOSIS));

    let evicted = RepeatBreaker::default();
    assert!(observe(&evicted, &oldest, STABLE_OUTPUT, start).is_none());
    assert!(observe(
        &evicted,
        &oldest,
        STABLE_OUTPUT,
        start + Duration::from_secs(15),
    )
    .is_none());
    for index in 0..254 {
        let _ = observe(
            &evicted,
            &filler,
            STABLE_OUTPUT,
            start + Duration::from_secs(16 + index),
        );
    }
    assert!(observe(
        &evicted,
        &oldest,
        STABLE_OUTPUT,
        start + Duration::from_secs(270),
    )
    .is_none());
}

#[test]
fn repeat_breaker_ndjson_real_binary_uses_shared_transport_fixture() {
    let project = tempfile::tempdir().expect("repeat breaker NDJSON project");
    std::fs::write(project.path().join("stable.repeat-fixture"), "stable")
        .expect("write repeat fixture");
    let mut aft = AftProcess::spawn();
    aft.configure(project.path());
    let mut texts = Vec::new();

    for (index, description) in DESCRIPTIONS.into_iter().enumerate() {
        let response = aft.send_with_timeout(
            &serde_json::to_string(&json!({
                "id": format!("repeat-ndjson-{index}"),
                "command": "tool_call",
                "session_id": SESSION,
                "name": "glob",
                "arguments": transport_fixture_arguments(project.path(), description),
            }))
            .expect("serialize repeat request"),
            ndjson_glob_response_timeout(index),
        );
        let text = response["text"]
            .as_str()
            .unwrap_or_else(|| panic!("tool response missing text: {response:?}"))
            .to_string();
        assert!(!text.is_empty(), "empty tool response text: {response:?}");
        texts.push(text);
        // The plugin drains background completions after every agent tool call
        // under the same session. The drain must neither reset the agent call's
        // key nor accumulate its own repeat count.
        let drain = aft.send_with_timeout(
            &serde_json::to_string(&json!({
                "id": format!("repeat-ndjson-drain-{index}"),
                "command": "tool_call",
                "session_id": SESSION,
                "name": "bash_drain_completions",
                "arguments": { "session_id": SESSION },
            }))
            .expect("serialize drain request"),
            Duration::from_secs(5),
        );
        assert!(
            drain["success"].as_bool().unwrap_or(false),
            "drain between agent calls must succeed: {drain:?}"
        );
        assert!(
            !drain["text"]
                .as_str()
                .unwrap_or_default()
                .contains("<system-reminder>"),
            "plumbing calls must not accumulate a repeat count: {drain:?}"
        );
        if index < 2 {
            std::thread::sleep(Duration::from_secs(16));
        }
    }

    assert_transport_repeat_sequence(&texts);
    assert!(aft.shutdown().success());
}

#[test]
fn repeat_breaker_ndjson_tool_call_steers_a_rewritten_bash_grep() {
    let project = tempfile::tempdir().expect("rewritten bash repeat project");
    write_rewritten_grep_fixture(project.path());
    let mut aft = AftProcess::spawn();
    let configured = aft.send(
        &json!({
            "id": "cfg",
            "command": "configure",
            "harness": "opencode",
            "project_root": project.path(),
            "config": crate::test_helpers::user_config(json!({
                "bash": { "rewrite": true },
                "indexes": { "trigram": false, "semantic": false, "callgraph": false },
            })),
        })
        .to_string(),
    );
    assert_eq!(configured["success"], true, "configure: {configured:?}");
    let mut texts = Vec::new();

    for (index, description) in DESCRIPTIONS.into_iter().enumerate() {
        let response = aft.send_with_timeout(
            &serde_json::to_string(&json!({
                "id": format!("repeat-ndjson-bash-{index}"),
                "command": "tool_call",
                "session_id": SESSION,
                "name": "bash",
                "arguments": rewritten_bash_grep_arguments(description),
            }))
            .expect("serialize rewritten bash request"),
            Duration::from_secs(10),
        );
        let text = response["text"]
            .as_str()
            .unwrap_or_else(|| panic!("tool response missing text: {response:?}"))
            .to_string();
        assert_answered_by_rewrite(&text);
        texts.push(text);
        if index < 2 {
            std::thread::sleep(Duration::from_secs(16));
        }
    }

    assert_transport_repeat_sequence(&texts);
    assert!(aft.shutdown().success());
}

#[test]
fn repeat_breaker_standalone_raw_bash_steers_on_every_answer_path() {
    // The Pi plugin and the OpenCode plugin in standalone mode send each model
    // bash call as a top-level `bash` request, arguments nested under `params`,
    // and show the model the response's `output`.
    let project = tempfile::tempdir().expect("raw bash repeat project");
    let gate = tempfile::tempdir().expect("repeat promotion gate");
    let release = gate.path().join("release");
    write_rewritten_grep_fixture(project.path());
    let wait_ms = REPEAT_FOREGROUND_WAIT_MS.to_string();
    let mut aft = AftProcess::spawn_with_env(&[(
        "AFT_TEST_FOREGROUND_WAIT_MS",
        std::ffi::OsStr::new(&wait_ms),
    )]);
    let configured = aft.send(
        &json!({
            "id": "cfg",
            "command": "configure",
            "harness": "pi",
            "project_root": project.path(),
            "config": crate::test_helpers::user_config(json!({
                "bash": { "rewrite": true },
                "indexes": { "trigram": false, "semantic": false, "callgraph": false },
            })),
        })
        .to_string(),
    );
    assert_eq!(configured["success"], true, "configure: {configured:?}");
    let mut rewritten = Vec::new();
    let mut finished = Vec::new();
    let mut promoted = Vec::new();

    for (index, description) in DESCRIPTIONS.into_iter().enumerate() {
        for (kind, arguments) in [
            ("rewritten", rewritten_bash_grep_arguments(description)),
            ("finished", finished_bash_arguments(description)),
            ("promoted", promoted_bash_arguments(description, &release)),
        ] {
            let mut params = arguments;
            let object = params.as_object_mut().expect("bash arguments object");
            object.insert("workdir".to_string(), json!(project.path()));
            object.insert("background".to_string(), json!(false));
            object.insert("notify_on_completion".to_string(), json!(false));
            object.insert("pty".to_string(), json!(false));
            object.insert("foreground_orchestrate".to_string(), json!(true));
            object.insert("wait".to_string(), json!(false));
            let release_guard = (kind == "promoted").then(|| ReleaseOnDrop::new(&release));
            let response = aft.send_with_timeout(
                &serde_json::to_string(&json!({
                    "id": format!("repeat-raw-bash-{kind}-{index}"),
                    "command": "bash",
                    "session_id": SESSION,
                    "params": params,
                }))
                .expect("serialize raw bash request"),
                Duration::from_secs(60),
            );
            drop(release_guard);
            if response["status"] == "running" {
                let task_id = response["task_id"].as_str().expect("running task id");
                wait_for_raw_bash_completion(&mut aft, task_id);
            }
            if kind == "promoted" {
                std::fs::remove_file(&release).expect("reset promotion gate for the same command");
            }
            assert_eq!(response["success"], true, "{kind} raw bash: {response:?}");
            let output = response["output"]
                .as_str()
                .unwrap_or_else(|| panic!("raw bash response missing output: {response:?}"))
                .to_string();
            match kind {
                "rewritten" => {
                    assert_answered_by_rewrite(&output);
                    rewritten.push(output);
                }
                "finished" => {
                    assert_finished_in_foreground(&output);
                    finished.push(output);
                }
                _ => {
                    assert_promoted(&output);
                    promoted.push(output);
                }
            }
        }
        if index < 2 {
            std::thread::sleep(Duration::from_secs(16));
        }
    }

    assert_third_call_steers("rewritten grep", &rewritten, true);
    assert_third_call_steers("foreground-finished bash", &finished, true);
    // Each promotion names a new task, so the output drifts.
    assert_third_call_steers("promoted bash", &promoted, false);
    assert!(aft.shutdown().success());
}

fn wait_for_raw_bash_completion(aft: &mut AftProcess, task_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let response = aft.send(
            &json!({"id":"repeat-bash-cleanup", "command":"bash_status", "session_id":SESSION,
                    "params":{"task_id":task_id}})
            .to_string(),
        );
        assert_eq!(response["success"], true, "{response:?}");
        match response["status"].as_str() {
            Some("completed") => return,
            Some("running" | "starting") if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => panic!("repeat bash did not complete successfully: {response:?}"),
        }
    }
}

#[test]
fn repeat_breaker_never_steers_previewed_mutations() {
    // Hoisted mutations send a preview and then the apply for one model call.
    // Neither half is polling, even after three identical applied writes span
    // the breaker's time threshold.
    let project = tempfile::tempdir().expect("preview repeat project");
    let target = project.path().join("notes.txt");
    let mut aft = AftProcess::spawn();
    aft.configure(project.path());
    let mut texts = Vec::new();

    for cycle in 0..3 {
        for preview in [true, false] {
            let mut request = json!({
                "id": format!("preview-repeat-{cycle}-{preview}"),
                "command": "tool_call",
                "session_id": SESSION,
                "name": "write",
                "arguments": { "path": target, "content": "same body\n" },
            });
            if preview {
                request["preview"] = json!(true);
            }
            let response = aft.send_with_timeout(
                &serde_json::to_string(&request).expect("serialize write request"),
                Duration::from_secs(10),
            );
            assert!(
                response["success"].as_bool().unwrap_or(false),
                "write must succeed: {response:?}"
            );
            texts.push(response["text"].as_str().unwrap_or_default().to_string());
        }
        if cycle < 2 {
            // Remove the file so the next identical write creates it again;
            // writing unchanged content is refused as `no_change`.
            std::fs::remove_file(&target).expect("remove written file");
            std::thread::sleep(Duration::from_secs(31));
        }
    }

    for (index, text) in texts.iter().enumerate() {
        assert!(
            !text.contains("<system-reminder>"),
            "call {index} must not steer after three genuine writes: {text:?}"
        );
    }
    assert!(aft.shutdown().success());
}

#[test]
fn repeat_breaker_escalates_from_sixth_call() {
    let breaker = RepeatBreaker::default();
    let start = Instant::now();
    let input = json!({ "command": "ci status" });
    let mut sixth = None;

    for index in 0..6 {
        sixth = observe(
            &breaker,
            &input,
            STABLE_OUTPUT,
            start + Duration::from_secs(index * 10),
        );
    }

    let sixth = sixth.expect("sixth identical call must escalate");
    assert!(sixth.contains(IDENTICAL_DIAGNOSIS));
    assert!(sixth.contains("The turn must end now with no further tool call"));
}

#[test]
fn repeat_breaker_real_two_grant_outside_search_and_terminal_denial_and_interleaved_calls() {
    // End-to-end against the real `aft` process with `file_access.outside_project: "ask"`:
    // 1) Real `aft_search` on a file inside an external git repo triggers TWO
    //    distinct outside permission asks (first the file, then its containing
    //    search root) before succeeding. Carrying `repeat_ask_token` across
    //    the host retry loop counts the whole 3-round negotiation as 1 logical
    //    call and never fires the repeat breaker even past the 30s span.
    // 2) Repeated host-denied calls settle via `repeat_permission_denied`; the
    //    intermediate asks never emit reminders, and the 3rd terminal refusal
    //    returns an IDENTICAL steering reminder for the host to attach to the
    //    model-facing error.
    // 3) Interleaved identical calls get distinct ask tokens so approving call
    //    A never consumes call B's provisional slot, and settling/abandoning
    //    call B never corrupts output comparison for a later call C.
    // Place the workspace under CARGO_MANIFEST_DIR (not the system temp dir),
    // because the standalone temp exemption allows paths under $TMPDIR without
    // prompting.
    let workspace = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .expect("repeat permission workspace outside system tmpdir");
    let project = workspace.path().join("project");
    let outside_repo = workspace.path().join("outside-repo");
    let outside_subdir = outside_repo.join("src");
    std::fs::create_dir_all(&project).expect("create project");
    std::fs::create_dir_all(&outside_repo).expect("create outside repo");
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&project)
            .status()
            .expect("git init project")
            .success(),
        "git init project failed"
    );
    assert!(
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&outside_repo)
            .status()
            .expect("git init outside_repo")
            .success(),
        "git init outside_repo failed"
    );
    std::fs::create_dir_all(&outside_subdir).expect("create outside subdir");
    let target_file = outside_subdir.join("needle.rs");
    std::fs::write(&target_file, "pub fn unique_permission_needle() {}\n")
        .expect("write outside search target");
    let denied_file = outside_repo.join("denied.txt");
    std::fs::write(&denied_file, "secret\n").expect("write outside denied target");

    let mut aft = AftProcess::spawn();
    let configured = aft.send(
        &json!({
            "id": "cfg-perm-repeat",
            "command": "configure",
            "harness": "opencode",
            "project_root": project,
            "config": crate::test_helpers::user_config(json!({
                "file_access": { "outside_project": "ask" },
                "indexes": { "trigram": false, "semantic": false, "callgraph": false },
            })),
        })
        .to_string(),
    );
    assert_eq!(configured["success"], true, "configure: {configured:?}");

    // --- 1) Real two-grant `search` retry loop over > 30s ---
    // Pass the concrete external subfolder (`outside_subdir`) so search asks
    // first for that subfolder and then for its containing search root
    // (`outside_repo`), then returns the real match after both grants succeed.
    let search_session = "perm-search-session";
    let mut granted: Vec<String> = Vec::new();
    let mut ask_token: Option<String> = None;
    let mut ask_rounds = 0_usize;
    let mut asked_paths: Vec<String> = Vec::new();
    let mut final_search_text = String::new();
    for round in 0..5 {
        let mut arguments = json!({
            "pattern": "unique_permission_needle",
            "path": outside_subdir,
        });
        if !granted.is_empty() {
            arguments["permissions_granted"] = json!(granted);
        }
        if let Some(token) = &ask_token {
            arguments["repeat_ask_token"] = json!(token);
        }
        let response = aft.send_with_timeout(
            &json!({
                "id": format!("two-grant-search-{round}"),
                "command": "tool_call",
                "session_id": search_session,
                "name": "search",
                "arguments": arguments,
            })
            .to_string(),
            Duration::from_secs(30),
        );
        let continuation: Vec<String> = response["permissions_continuation"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if response["success"] == false && response["code"] == "permission_required" {
            ask_rounds += 1;
            let text = response["text"].as_str().unwrap_or_default();
            assert!(
                !text.contains("<system-reminder>"),
                "intermediate ask round {round} must not emit a reminder: {text:?}"
            );
            let token = response["repeat_ask_token"]
                .as_str()
                .expect("permission_required must include repeat_ask_token")
                .to_string();
            if let Some(prev) = &ask_token {
                assert_ne!(
                    prev, &token,
                    "each follow-up ask round must rotate repeat_ask_token so stale replies cannot settle it"
                );
            }
            ask_token = Some(token);
            granted = continuation;
            for ask in response["asks"].as_array().into_iter().flatten() {
                if let Some(path) = ask["path"].as_str() {
                    asked_paths.push(path.to_string());
                }
                if let Some(id) = ask["grant_id"].as_str() {
                    if !granted.iter().any(|g| g == id) {
                        granted.push(id.to_string());
                    }
                }
            }
            // Spread the two approvals across > 30s so a broken implementation
            // counting permission retries as separate calls would fire here.
            std::thread::sleep(Duration::from_secs(16));
            continue;
        }
        assert_eq!(
            response["success"], true,
            "two-grant search must succeed after approving subdir + root: {response:?}"
        );
        final_search_text = response["text"].as_str().unwrap_or_default().to_string();
        break;
    }
    assert!(
        ask_rounds >= 2,
        "outside subfolder search must require at least 2 permission grants (subdir + root), got {ask_rounds}"
    );
    let canon_subdir =
        std::fs::canonicalize(&outside_subdir).unwrap_or_else(|_| outside_subdir.clone());
    let canon_root = std::fs::canonicalize(&outside_repo).unwrap_or_else(|_| outside_repo.clone());
    assert!(
        asked_paths.iter().any(|p| {
            p == &canon_subdir.to_string_lossy() || p == &outside_subdir.to_string_lossy()
        }),
        "search must explicitly ask for the target folder grant, got asks: {asked_paths:?}"
    );
    assert!(
        asked_paths.iter().any(|p| {
            p == &canon_root.to_string_lossy() || p == &outside_repo.to_string_lossy()
        }),
        "search must explicitly ask for the containing search root grant, got asks: {asked_paths:?}"
    );
    assert!(
        final_search_text.contains("unique_permission_needle"),
        "search must find the target file: {final_search_text:?}"
    );
    assert!(
        !final_search_text.contains("<system-reminder>"),
        "single logical two-grant search spanning > 30s must not trigger repeat breaker: {final_search_text:?}"
    );

    // Also prove the exact external-file two-grant sequence (`target_file` ->
    // `outside_repo` root) does not trigger a repeat reminder even when the
    // final response is `file_scope_unavailable` after two separate grants.
    let file_search_session = "perm-file-search-session";
    let mut file_granted: Vec<String> = Vec::new();
    let mut file_ask_token: Option<String> = None;
    let mut file_asked_paths: Vec<String> = Vec::new();
    let mut file_final_code = String::new();
    let mut file_final_text = String::new();
    for round in 0..5 {
        let mut arguments = json!({
            "pattern": "unique_permission_needle",
            "path": target_file,
        });
        if !file_granted.is_empty() {
            arguments["permissions_granted"] = json!(file_granted);
        }
        if let Some(token) = &file_ask_token {
            arguments["repeat_ask_token"] = json!(token);
        }
        let response = aft.send_with_timeout(
            &json!({
                "id": format!("two-grant-file-search-{round}"),
                "command": "tool_call",
                "session_id": file_search_session,
                "name": "search",
                "arguments": arguments,
            })
            .to_string(),
            Duration::from_secs(30),
        );
        let continuation: Vec<String> = response["permissions_continuation"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if response["success"] == false && response["code"] == "permission_required" {
            let token = response["repeat_ask_token"]
                .as_str()
                .expect("permission_required must include repeat_ask_token")
                .to_string();
            if let Some(prev) = &file_ask_token {
                assert_ne!(
                    prev, &token,
                    "file search follow-up ask must rotate repeat_ask_token"
                );
            }
            file_ask_token = Some(token);
            file_granted = continuation;
            for ask in response["asks"].as_array().into_iter().flatten() {
                if let Some(path) = ask["path"].as_str() {
                    file_asked_paths.push(path.to_string());
                }
                if let Some(id) = ask["grant_id"].as_str() {
                    if !file_granted.iter().any(|g| g == id) {
                        file_granted.push(id.to_string());
                    }
                }
            }
            continue;
        }
        file_final_code = response["code"].as_str().unwrap_or_default().to_string();
        file_final_text = response["text"].as_str().unwrap_or_default().to_string();
        break;
    }
    let canon_target = std::fs::canonicalize(&target_file).unwrap_or_else(|_| target_file.clone());
    assert!(
        file_asked_paths.iter().any(|p| {
            p == &canon_target.to_string_lossy() || p == &target_file.to_string_lossy()
        }),
        "file search must explicitly ask for the target file grant, got asks: {file_asked_paths:?}"
    );
    assert!(
        file_asked_paths.iter().any(|p| {
            p == &canon_root.to_string_lossy() || p == &outside_repo.to_string_lossy()
        }),
        "file search must explicitly ask for the containing root grant, got asks: {file_asked_paths:?}"
    );
    assert_eq!(file_final_code, "file_scope_unavailable");
    assert!(!file_final_text.contains("<system-reminder>"));

    // --- 2) Host-denied loop fires IDENTICAL on the 3rd terminal refusal ---
    let deny_session = "perm-deny-session";
    let deny_args = json!({ "path": denied_file });
    let mut reminders = Vec::new();
    for idx in 0..3 {
        let ask = aft.send_with_timeout(
            &json!({
                "id": format!("deny-ask-{idx}"),
                "command": "tool_call",
                "session_id": deny_session,
                "name": "read",
                "arguments": deny_args,
            })
            .to_string(),
            Duration::from_secs(15),
        );
        assert_eq!(ask["code"], "permission_required", "expected ask: {ask:?}");
        assert!(
            !ask["text"]
                .as_str()
                .unwrap_or_default()
                .contains("<system-reminder>"),
            "ask #{idx} must not emit a reminder before host refusal: {ask:?}"
        );
        let token = ask["repeat_ask_token"]
            .as_str()
            .expect("denied ask must carry repeat_ask_token");
        let settled = aft.send_with_timeout(
            &json!({
                "id": format!("deny-settle-{idx}"),
                "command": "repeat_permission_denied",
                "session_id": deny_session,
                "params": {
                    "ask_token": token,
                    "tool": "read",
                    "arguments": deny_args,
                    "message": "Permission denied: external_directory is denied by host rules.",
                },
            })
            .to_string(),
            Duration::from_secs(10),
        );
        assert_eq!(settled["success"], true, "settle failed: {settled:?}");
        reminders.push(settled["reminder"].as_str().map(str::to_owned));
        if idx < 2 {
            std::thread::sleep(Duration::from_secs(16));
        }
    }
    assert!(reminders[0].is_none(), "1st refusal must not steer");
    assert!(reminders[1].is_none(), "2nd refusal must not steer");
    let third_reminder = reminders[2]
        .as_deref()
        .expect("3rd terminal refusal after > 30s must return a repeat reminder");
    assert!(
        third_reminder.contains(IDENTICAL_DIAGNOSIS),
        "3rd identical terminal refusal must use IDENTICAL diagnosis: {third_reminder:?}"
    );

    // --- 3) Interleaved identical calls keep separate ask tokens ---
    let interleave_session = "perm-interleave-session";
    let read_args = json!({ "path": target_file });
    let ask_a = aft.send_with_timeout(
        &json!({
            "id": "interleave-ask-a",
            "command": "tool_call",
            "session_id": interleave_session,
            "name": "read",
            "arguments": read_args,
        })
        .to_string(),
        Duration::from_secs(15),
    );
    assert_eq!(ask_a["code"], "permission_required", "ask A: {ask_a:?}");
    let tok_a = ask_a["repeat_ask_token"]
        .as_str()
        .expect("tok A")
        .to_string();
    let grant_a = ask_a["asks"][0]["grant_id"]
        .as_str()
        .expect("grant A")
        .to_string();

    let ask_b = aft.send_with_timeout(
        &json!({
            "id": "interleave-ask-b",
            "command": "tool_call",
            "session_id": interleave_session,
            "name": "read",
            "arguments": read_args,
        })
        .to_string(),
        Duration::from_secs(15),
    );
    assert_eq!(ask_b["code"], "permission_required", "ask B: {ask_b:?}");
    let tok_b = ask_b["repeat_ask_token"]
        .as_str()
        .expect("tok B")
        .to_string();
    assert_ne!(
        tok_a, tok_b,
        "concurrent identical calls must receive distinct ask tokens"
    );

    // Approve call A while call B remains pending, then explicitly settle call B
    // as denied using tok_b. If call A had consumed call B's pending slot,
    // settling tok_b would be a no-op and call C would only see 2 completed calls
    // instead of firing on the 3rd completed call.
    let ok_a = aft.send_with_timeout(
        &json!({
            "id": "interleave-ok-a",
            "command": "tool_call",
            "session_id": interleave_session,
            "name": "read",
            "arguments": {
                "path": target_file,
                "permissions_granted": [grant_a],
                "repeat_ask_token": tok_a,
            },
        })
        .to_string(),
        Duration::from_secs(15),
    );
    assert_eq!(ok_a["success"], true, "call A retry: {ok_a:?}");
    assert!(
        !ok_a["text"]
            .as_str()
            .unwrap_or_default()
            .contains("<system-reminder>"),
        "call A must not steer"
    );

    let settle_b = aft.send_with_timeout(
        &json!({
            "id": "interleave-deny-b",
            "command": "repeat_permission_denied",
            "session_id": interleave_session,
            "params": {
                "ask_token": tok_b,
                "message": "Permission denied: user rejected call B.",
            },
        })
        .to_string(),
        Duration::from_secs(10),
    );
    assert_eq!(settle_b["success"], true, "settle B failed: {settle_b:?}");
    assert!(
        settle_b["reminder"].is_null(),
        "2nd completed observation must not steer yet: {settle_b:?}"
    );

    // Wait > 30s, then run a fresh call C (ask -> approve). Total completed
    // observations = 3 (A + explicitly settled denied B + C), proving A left
    // B's token intact for settlement.
    std::thread::sleep(Duration::from_secs(31));
    let ask_c = aft.send_with_timeout(
        &json!({
            "id": "interleave-ask-c",
            "command": "tool_call",
            "session_id": interleave_session,
            "name": "read",
            "arguments": read_args,
        })
        .to_string(),
        Duration::from_secs(15),
    );
    assert_eq!(ask_c["code"], "permission_required", "ask C: {ask_c:?}");
    let tok_c = ask_c["repeat_ask_token"]
        .as_str()
        .expect("tok C")
        .to_string();
    let grant_c = ask_c["asks"][0]["grant_id"]
        .as_str()
        .expect("grant C")
        .to_string();
    let ok_c = aft.send_with_timeout(
        &json!({
            "id": "interleave-ok-c",
            "command": "tool_call",
            "session_id": interleave_session,
            "name": "read",
            "arguments": {
                "path": target_file,
                "permissions_granted": [grant_c],
                "repeat_ask_token": tok_c,
            },
        })
        .to_string(),
        Duration::from_secs(15),
    );
    assert_eq!(ok_c["success"], true, "call C retry: {ok_c:?}");
    let text_c = ok_c["text"].as_str().unwrap_or_default();
    assert!(
        text_c.contains("<system-reminder>"),
        "call C must steer after A succeeded and B's own token settled: {text_c:?}"
    );

    // --- 4) Real shell (`bash`) permission ask -> host denial loop ---
    let bash_session = "perm-bash-deny-session";
    let bash_args = json!({
        "command": "echo hi",
        "permissions_requested": true,
    });
    let mut bash_reminders = Vec::new();
    for idx in 0..3 {
        let ask = aft.send_with_timeout(
            &json!({
                "id": format!("bash-deny-ask-{idx}"),
                "command": "bash",
                "session_id": bash_session,
                "params": bash_args,
            })
            .to_string(),
            Duration::from_secs(15),
        );
        assert_eq!(
            ask["code"], "permission_required",
            "expected bash ask: {ask:?}"
        );
        let token = ask["repeat_ask_token"]
            .as_str()
            .expect("bash permission_required must include repeat_ask_token");
        let settled = aft.send_with_timeout(
            &json!({
                "id": format!("bash-deny-settle-{idx}"),
                "command": "repeat_permission_denied",
                "session_id": bash_session,
                "params": {
                    "ask_token": token,
                    "message": "Permission denied for this shell command: `echo hi`.",
                },
            })
            .to_string(),
            Duration::from_secs(10),
        );
        assert_eq!(settled["success"], true, "bash settle failed: {settled:?}");
        bash_reminders.push(settled["reminder"].as_str().map(str::to_owned));
        if idx < 2 {
            std::thread::sleep(Duration::from_secs(16));
        }
    }
    assert!(
        bash_reminders[0].is_none(),
        "1st bash refusal must not steer"
    );
    assert!(
        bash_reminders[1].is_none(),
        "2nd bash refusal must not steer"
    );
    let third_bash = bash_reminders[2]
        .as_deref()
        .expect("3rd bash terminal refusal after > 30s must return a repeat reminder");
    assert!(
        third_bash.contains(IDENTICAL_DIAGNOSIS),
        "3rd identical bash terminal refusal must use IDENTICAL diagnosis: {third_bash:?}"
    );

    assert!(aft.shutdown().success());
}
