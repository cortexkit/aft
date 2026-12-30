//! AFT's line about a closed login names `escape_sandbox` only to a session
//! whose bash schema has that argument.

use super::*;
use aft_engine::bash_background::closed_login::MissedLogin;
use aft_engine::bash_background::persistence::{
    read_task, resolve_task_layout, session_tasks_dir, PersistedTask,
};

/// Run a command in the session's sandbox and return its record.
async fn run(
    f: &Fixture,
    identity: &RouteIdentity,
    name: &str,
    pin: Option<String>,
) -> PersistedTask {
    let (completed, _touched) = submit_head_dispatch(
        f,
        identity,
        name,
        json!({"command": "exit 3"}),
        pin,
        |req, ctx| crate::commands::bash::handle(&req, ctx),
    );
    let done = escape_reply(completed).await;
    let response = done.response_for_test();
    assert_eq!(response.data["exit_code"], 3, "{response:?}");
    let harness: aft_base::harness::Harness = identity.harness.parse().unwrap();
    let storage = f.ctx.config().storage_dir.clone().unwrap();
    let storage = storage.join(harness.storage_segment());
    let task = resolve_task_layout(
        &session_tasks_dir(&storage, &identity.session),
        response.data["task_id"].as_str().unwrap(),
    )
    .unwrap();
    read_task(&task.paths.json).unwrap()
}

#[tokio::test]
async fn closed_login_line_offers_escape_where_the_schema_does() {
    let _lock = CONSENT_TEST_LOCK.lock().await;
    let f = fixture(FakeCingulate::up());
    let head = head(&f);
    let worker = escape_worker(&f);
    let launcher = f.dir.path().join("pass-through");
    // The Rust test binary cannot act as AFT's sandbox launcher. This one runs
    // the command without confining it.
    crate::executable_cache::write_executable(
        &launcher,
        b"#!/bin/sh\nwhile [ \"$#\" -gt 0 ] && [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
    )
    .unwrap();
    let _launcher =
        aft_engine::test_bridge::bash_remote::sandbox_spawn::install_sandbox_launcher_for_test(
            &head.project_root,
            launcher,
        );
    f.ctx.update_config(|config| {
        config.sandbox.profile.head = SandboxMode::Credentials;
        config.sandbox.profile.worker = SandboxMode::Credentials;
    });
    for (name, identity, offered) in [
        ("closed-login-head", &head, true),
        ("closed-login-worker", &worker, true),
        // This worker's agent isn't known, so no card can name it.
        ("closed-login-no-card", &f.worker, false),
    ] {
        let schema = remote_policy::catalog(json!({}), identity, &f.ctx).unwrap();
        let bash = schema["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "bash")
            .unwrap();
        assert_eq!(
            bash["input_schema"]["properties"]
                .get("escape_sandbox")
                .is_some(),
            offered,
            "{name}"
        );
        let task = run(&f, identity, name, Some(shell_catalog_pin(bash))).await;
        let closed = task.closed_logins.expect(name);
        let line = MissedLogin::Place {
            place: "~/.ssh".into(),
            escape_advice: closed.escape_advice,
        }
        .notice();
        assert_eq!(
            line.contains("with escape_sandbox"),
            offered,
            "{name}: {line}"
        );
        assert!(!closed.gh_broker && !closed.git_cards, "{name}");
    }
    // The old head schema without the argument has the same digest as the
    // schema still offered to a session that can't file a card.
    let no_argument = shell_catalog_pin(&shell_catalog_entry(&f, &f.worker));
    for (name, pin, suffix) in [
        (
            "closed-login-old-head",
            Some(no_argument),
            "ask the person to run the command.",
        ),
        (
            "closed-login-pinless-head",
            None,
            "if your shell tool has no `escape_sandbox`, ask them to run it.",
        ),
    ] {
        let task = run(&f, &head, name, pin).await;
        let line = MissedLogin::Place {
            place: "~/.ssh".into(),
            escape_advice: task.closed_logins.expect(name).escape_advice,
        }
        .notice();
        assert!(line.ends_with(suffix), "{name}: {line}");
        assert!(!line.contains("with escape_sandbox"), "{name}: {line}");
    }
    // At `off` the logins are open.
    f.ctx
        .update_config(|config| config.sandbox.profile.head = SandboxMode::Off);
    let task = run(&f, &head, "closed-login-off", None).await;
    assert_eq!(task.closed_logins, None);
}
