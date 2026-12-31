//! Runner routes ignore `disabled_tools`, and the global catalog lists every tool.

use super::*;

#[test]
fn subc_bridge_runner_and_module_catalog_ignore_disabled_tools() {
    run_subc_bridge_production_test_with_user_config(
        "subc_bridge_runner_and_module_catalog_ignore_disabled_tools",
        Duration::from_secs(30),
        r#"{ "disabled_tools": ["aft_delete", "bash", "read"] }"#,
        drive_disabled_tools_daemon,
        |_, _, _| {},
        bridge_dispatch,
    );
}

async fn drive_disabled_tools_daemon(input: FakeDaemonInput) {
    let (
        FakeDaemonSession {
            mut stream, root1, ..
        },
        hello,
    ) = readiness::open_fake_daemon_session_starting(input, &[], true).await;
    aft_subc::testing::serve_initial_settings(&mut stream).await;

    let disabled = ["delete", "bash"];
    assert_eq!(hello.manifest.ready, Some(false));
    let hello_tools = catalog_tool_names(&hello.manifest.provides);
    for hidden in disabled {
        assert!(hello_tools.contains(&hidden), "HELLO omits {hidden}");
    }

    // The module-wide catalog lists disabled tools because runners still use them.
    let (corr, provides) = read_ready_catalog_update(&mut stream).await;
    let advertised = catalog_tool_names(&provides);
    for kept in ["delete", "bash", "move", "read", "bash_status"] {
        assert!(
            advertised.contains(&kept),
            "{kept} stays advertised: {advertised:?}"
        );
    }
    ack_catalog_update(&mut stream, corr).await;
    readiness::wait_for_settings_ready(&mut stream).await;

    std::fs::write(root1.join("runner-read.txt"), "runner may read me\n").unwrap();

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
        minimal_bind_doc(),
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
        json!({ "path": "runner-read.txt" }),
        "runner read",
    )
    .await;
    assert_tool_success(&read, "runner read");

    send_connection_goodbye(&mut stream).await;
}
