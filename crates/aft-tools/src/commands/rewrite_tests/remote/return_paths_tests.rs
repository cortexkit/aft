use super::*;

#[tokio::test]
async fn runon_return_paths_read_lists_new_side_checkout_directory() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    git_fixture(&project);
    let checkout = temp.path().join("checkout");
    add_git_worktree(&project, &checkout, "returned-directory");
    let alias = temp.path().join("side-checkout");
    std::os::unix::fs::symlink(&checkout, &alias).unwrap();
    let ctx = restarted_context(&project);

    let out = alias.join("dist");
    let read = |id: &str, path: &std::path::Path| {
        crate::commands::read::handle_read(
            &crate::protocol::RawRequest {
                id: id.into(),
                command: "read".into(),
                params: serde_json::json!({"file": path, "limit": 25}),
                session_id: Some("session".into()),
                lsp_hints: None,
            },
            &ctx,
        )
    };
    let missing = read("before-copy-back", &out);
    assert!(!missing.success, "{missing:?}");
    assert_eq!(missing.data["code"], "not_found", "{missing:?}");

    let daemon = return_daemon("failed-missing").await;
    let mut call = return_call(&["dist/hello.txt", "dist/absent.txt"]);
    call["workdir"] = serde_json::json!(alias);
    let (reply, _) = orchestrated_reply(&ctx, &daemon, call).await;
    assert!(reply.success, "{reply:?}");
    let returned = out.join("hello.txt");
    let bytes = fs::read(&returned).unwrap_or_else(|error| panic!("{error}: {reply:?}"));
    assert_eq!(bytes, b"hello");

    let listing = read("after-copy-back", &out);
    assert!(listing.success, "{listing:?}");
    assert_eq!(listing.data["entries"], serde_json::json!(["hello.txt"]));
    let file = read("returned-file", &returned);
    assert!(file.success, "{file:?}");
    assert_eq!(file.data["content"], "1: hello\n");

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // Change resolution after policy has checked the path. A stat failure
        // at the caller's alias does not mean the returned directory vanished.
        crate::commands::read::after_authorization_for_test(move || {
            fs::remove_file(&alias).unwrap();
            std::os::unix::fs::symlink(&alias, &alias).unwrap();
        });
        let failed_stat = read("stat-at-broken-alias", &out);
        assert_eq!(fs::read(checkout.join("dist/hello.txt")).unwrap(), b"hello");
        assert!(!failed_stat.success, "{failed_stat:?}");
        assert_eq!(failed_stat.data["code"], "io_error", "{failed_stat:?}");
        assert_eq!(
            failed_stat.data["message"],
            format!(
                "read: failed to stat file: {}",
                std::io::Error::from_raw_os_error(libc::ELOOP)
            )
        );
    }
}

#[tokio::test]
async fn runon_windows_with_return_paths_submits_and_copies_back() {
    const REQUESTED: &[&str] = &["dist/app.exe", "dist/absent.txt"];
    let daemon = aft_engine::test_bridge::bash_remote::remote_wire::daemon_with_capabilities(
        Script::ReturnVectorReporting {
            vector: "failed-missing",
            paths: REQUESTED,
            changed: REQUESTED,
            acknowledge_windows: true,
        },
        &[
            "exec-remote/v1",
            "exec-remote-return/v2",
            "exec-remote-windows/v1",
        ],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = restarted_context(dir.path());
    let mut call = return_call(REQUESTED);
    call["runon"] = serde_json::json!("windows");
    let (reply, _) = orchestrated_reply(&ctx, &daemon, call).await;
    assert!(reply.success, "{reply:?}");

    let runs = exec_runs(&daemon);
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["platform"], "windows");
    assert_eq!(runs[0]["return_paths"], serde_json::json!(REQUESTED));
    assert_eq!(runs[0]["return_chunked"], true);
    assert_eq!(runs[0]["return_max_bytes"], 10_485_760);
    assert_eq!(fs::read(dir.path().join("dist/app.exe")).unwrap(), b"hello");
    assert!(!dir.path().join("dist/absent.txt").exists());
}

#[tokio::test]
async fn runon_return_paths_can_copy_back_outside_cwd_but_inside_the_checkout() {
    const CAPTURE: &str = ".cortexkit/internal-docs/research/x/captures/a.png";
    const REQUESTED: &[&str] = &[
        "../.cortexkit/internal-docs/research/x/captures/a.png",
        "dist/absent.txt",
    ];
    let daemon = aft_engine::test_bridge::bash_remote::remote_wire::daemon_with_capabilities(
        Script::ReturnVectorReporting {
            vector: "failed-missing",
            paths: REQUESTED,
            changed: &[CAPTURE, "rune/dist/absent.txt", "rune/other.txt"],
            acknowledge_windows: false,
        },
        RETURN_CLAIMS,
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let ctx = restarted_context(dir.path());
    fs::create_dir(dir.path().join("rune")).unwrap();
    let mut call = return_call(REQUESTED);
    call["workdir"] = serde_json::json!("rune");
    let (reply, _) = orchestrated_reply(&ctx, &daemon, call).await;
    assert!(reply.success, "{reply:?}");
    assert_eq!(
        exec_runs(&daemon)[0]["return_paths"],
        serde_json::json!(REQUESTED)
    );
    let output = reply.data["output"].as_str().unwrap();
    let copied = fs::read(dir.path().join(CAPTURE))
        .unwrap_or_else(|error| panic!("return file missing: {error}; runner output: {output}"));
    assert_eq!(copied, b"hello");
    assert!(
        output.contains(
            "These files changed on the server and were NOT copied back:\n  \
             rune/dist/absent.txt\n  rune/other.txt"
        ),
        "{output}"
    );
    assert!(!output.contains("untracked files"), "{output}");
    assert!(
        !output.lines().any(|line| line.trim() == CAPTURE),
        "{output}"
    );
}
