//! `disabled_tools` over daemon routes: plugin routes refuse a disabled tool,
//! runner routes ignore the list, and the module-wide catalog lists every tool.

use super::*;

#[test]
fn subc_bridge_disabled_tools_are_refused_at_dispatch() {
    run_subc_bridge_production_test_with_user_config(
        "subc_bridge_disabled_tools_are_refused_at_dispatch",
        Duration::from_secs(30),
        r#"{ "disabled_tools": ["aft_delete", "bash", "read"] }"#,
        drive_disabled_tools_daemon,
        |_, _, _| {},
        tool_disabled_bridge_dispatch,
    );
}

fn tool_disabled_bridge_dispatch(req: RawRequest, ctx: &AppContext) -> Response {
    match req.command.as_str() {
        "configure" => aft::commands::configure::handle_configure(&req, ctx),
        "delete_file" => aft::commands::delete_file::handle_delete_file(&req, ctx),
        "read" => aft::commands::read::handle_read(&req, ctx),
        "bash" => aft::commands::bash::handle(&req, ctx),
        "bash_status" => aft::commands::bash_status::handle(&req, ctx),
        "bash_drain_completions" => aft::commands::bash_drain_completions::handle(&req, ctx),
        "bash_ack_completions" => aft::commands::bash_drain_completions::handle_ack(&req, ctx),
        other => Response::error(
            req.id,
            "unexpected_command",
            format!("unexpected tool-disabled bridge command: {other}"),
        ),
    }
}

async fn drive_disabled_tools_daemon(input: FakeDaemonInput) {
    let user_config = input.user_config_path.clone();
    let (
        FakeDaemonSession {
            mut stream, root1, ..
        },
        hello,
    ) = open_fake_daemon_session_with_ops(input, &[MODULE_TO_SUBC_OP_CATALOG_UPDATE]).await;

    let disabled = ["delete", "bash"];
    assert_eq!(hello.manifest.ready, Some(false));
    let hello_tools = catalog_tool_names(&hello.manifest.provides);
    for hidden in disabled {
        assert!(hello_tools.contains(&hidden), "HELLO omits {hidden}");
    }

    // The module-wide catalog lists every tool, disabled ones included:
    // runner sessions never apply `disabled_tools`, and a plugin route
    // refuses a disabled tool when it is called.
    let (corr, provides) = read_ready_catalog_update(&mut stream).await;
    let advertised = catalog_tool_names(&provides);
    for kept in ["delete", "bash", "move", "read", "bash_status"] {
        assert!(
            advertised.contains(&kept),
            "{kept} stays advertised: {advertised:?}"
        );
    }
    ack_catalog_update(&mut stream, corr).await;

    let victim = root1.join("victim.txt");
    std::fs::write(&victim, "keep me\n").expect("write delete target");
    let doc = json!({
        "indexes": { "trigram": false, "semantic": false, "callgraph": false },
    });
    send_route_bind_with_session_and_doc(
        &mut stream,
        1,
        10,
        &root1,
        "tool-disabled-session",
        doc.clone(),
    )
    .await;
    expect_route_bind_ack(&mut stream, 10).await;

    let assert_disabled = |response: &Value, tool: &str, label: &str| {
        assert_tool_error_code(response, "tool_disabled", label);
        let message = response["message"].as_str().unwrap_or_default();
        assert_eq!(
            message,
            format!("`{tool}` is disabled for this session. Use an available tool or ask the person to enable it and reconnect the session."),
            "{label}: refusal must name the tool and the fix: {response:?}"
        );
    };

    // Dispatch refuses a disabled tool even though the catalog hid it, under
    // its bare and prefixed names, and the file is untouched.
    for (corr, name) in [(100, "delete"), (101, "aft_delete")] {
        let delete = call_tool_response(
            &mut stream,
            1,
            corr,
            name,
            json!({ "files": ["victim.txt"] }),
            name,
        )
        .await;
        assert_disabled(&delete, "aft_delete", name);
    }
    assert!(victim.exists(), "a refused delete must not touch the file");
    let read = call_tool_response(
        &mut stream,
        1,
        107,
        "read",
        json!({ "filePath": "victim.txt" }),
        "disabled read",
    )
    .await;
    assert_disabled(&read, "read", "disabled read");

    // A disabled bash is refused before the command runs...
    let marker = root1.join("ran.txt");
    let bash = call_tool_response(
        &mut stream,
        1,
        102,
        "bash",
        json!({ "command": format!("touch {}", marker.display()) }),
        "disabled bash",
    )
    .await;
    assert_disabled(&bash, "bash", "disabled bash");
    assert!(!marker.exists(), "a refused bash must not run");
    // ...powershell is a separate tool and is not refused as disabled...
    let powershell = call_tool_response(
        &mut stream,
        1,
        103,
        "powershell",
        json!({ "command": "Write-Output hi" }),
        "powershell with bash disabled",
    )
    .await;
    assert_ne!(
        powershell["code"].as_str(),
        Some("tool_disabled"),
        "disabling bash must not disable powershell: {powershell:?}"
    );
    // ...and the plugin's own completion plumbing keeps working.
    let drain = call_tool_response(
        &mut stream,
        1,
        104,
        "bash_drain_completions",
        json!({}),
        "plumbing drain",
    )
    .await;
    assert_tool_success(&drain, "plumbing drain");
    let ack = call_tool_response(
        &mut stream,
        1,
        105,
        "bash_ack_completions",
        json!({ "task_ids": [] }),
        "plumbing ack",
    )
    .await;
    assert_tool_success(&ack, "plumbing ack");

    // A runner session (the CortexKit stack) ignores `disabled_tools`: the
    // persona alone picks its tools, so the same delete runs there.
    send_route_bind_with_harness_session_principal_and_doc(
        &mut stream,
        3,
        30,
        &root1,
        "runner",
        "tool-disabled-runner-session",
        Some(Principal::Direct),
        doc.clone(),
    )
    .await;
    expect_route_bind_ack(&mut stream, 30).await;
    let runner_victim = root1.join("runner-victim.txt");
    std::fs::write(&runner_victim, "runner may delete me\n").expect("write runner target");
    let delete = call_tool_response(
        &mut stream,
        3,
        300,
        "delete",
        json!({ "files": ["runner-victim.txt"] }),
        "runner delete",
    )
    .await;
    assert_tool_success(&delete, "runner delete");
    assert!(!runner_victim.exists(), "the runner's delete must run");
    let read = call_tool_response(
        &mut stream,
        3,
        301,
        "read",
        json!({ "filePath": "victim.txt" }),
        "runner read",
    )
    .await;
    assert_tool_success(&read, "runner read");

    // A config edit mid-session does not change this session's answer.
    std::fs::write(&user_config, r#"{ "disabled_tools": [] }"#).expect("rewrite user config");
    let delete = call_tool_response(
        &mut stream,
        1,
        106,
        "delete",
        json!({ "files": ["victim.txt"] }),
        "delete after mid-session edit",
    )
    .await;
    assert_disabled(&delete, "aft_delete", "delete after mid-session edit");
    assert!(victim.exists());

    // A new connect picks up the edited config.
    send_route_bind_with_session_and_doc(
        &mut stream,
        2,
        20,
        &root1,
        "tool-disabled-session-2",
        doc,
    )
    .await;
    expect_route_bind_ack(&mut stream, 20).await;
    let delete = call_tool_response(
        &mut stream,
        2,
        200,
        "delete",
        json!({ "files": ["victim.txt"] }),
        "delete after reconnect",
    )
    .await;
    assert_tool_success(&delete, "delete after reconnect");
    assert!(!victim.exists(), "the allowed delete must run");

    send_connection_goodbye(&mut stream).await;
}
