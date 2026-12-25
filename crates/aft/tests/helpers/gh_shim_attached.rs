use super::*;

fn shim_state(base: &Path) -> PathBuf {
    base.join("xdg/state/cortexkit/aft/gh-shim")
}

#[tokio::test]
async fn gh_shim_attached_all_off_asks_nobody_and_creates_no_state() {
    let mut jail = Jail::start_with_layout_and_env(
        None,
        None,
        true,
        "strict",
        false,
        false,
        |base, command| {
            std::fs::write(
                base.join("xdg/config/cortexkit/aft.jsonc"),
                r#"{"github":{"shim":false},"git":{"co_author":"off"}}"#,
            )
            .unwrap();
            command
                .env_remove("AFT_GH_SHIM_STATE_DIR")
                .env("SUBC_MODULE_ID", "aft")
                .env("SUBC_LAUNCH_NONCE", "gh-shim-off-fixture");
        },
    )
    .await;
    jail.bind_grant_head().await;
    let reply = jail.tool_reply_on_channel(2, "bash", json!({"description":"Check disabled routing", "command":"test -z \"${AFT_GH_SHIM_ENABLED+x}\" && printf SHIM_OFF"})).await;
    let text = model_text(&reply);
    assert!(text.contains("SHIM_OFF"), "{text}");
    let _ = tokio::time::timeout(Duration::from_millis(250), async {
        loop {
            let frame = next_frame(&mut jail.stream).await;
            jail.pending_frames.push_back(frame);
        }
    })
    .await;
    assert!(
        jail.read_holder.lock().unwrap().dials.is_empty(),
        "an attached all-off AFT must not ask Service Connections"
    );
    assert!(
        !shim_state(&jail.base).exists(),
        "an all-off attachment created shim state"
    );
}

#[tokio::test]
async fn gh_shim_attached_head_without_a_list_refuses_before_upstream() {
    let mut jail = Jail::start_with_layout_and_env(
        None,
        None,
        true,
        "strict",
        false,
        false,
        |base, command| {
            use std::os::unix::fs::PermissionsExt;
            let config = base.join("xdg/config/cortexkit/aft.jsonc");
            std::fs::write(
                config,
                r#"{"github":{"shim":true},"git":{"co_author":"off"}}"#,
            )
            .unwrap();
            let gh = base.join("bin/gh");
            std::fs::write(
                &gh,
                format!(
                    "#!/bin/sh\nprintf 'hit' > {}\nexit 73\n",
                    quote(&base.join("upstream-record"))
                ),
            )
            .unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            let path = std::env::join_paths(
                std::iter::once(base.join("bin"))
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap();
            command
                .env("PATH", path)
                .env_remove("SUBC_CONNECTION_FILE")
                .env("SUBC_MODULE_ID", "aft")
                .env("SUBC_LAUNCH_NONCE", "gh-shim-cold-fixture");
        },
    )
    .await;
    jail.bind_grant_head().await;
    let reply = jail.tool_reply_on_channel(2, "bash", json!({"description":"Check refusal without a list", "command":"printf 'marker=%s\\n' \"$AFT_GH_SHIM_ENABLED\"; gh issue comment 1 --body test; printf 'exit=%s\\n' \"$?\""})).await;
    let text = model_text(&reply);
    assert!(text.contains("marker=1"), "{text}");
    assert!(
        text.contains("exit=86")
            && text
                .contains("Service Connections hasn't said which repositories have a GitHub bot"),
        "{text}"
    );
    assert!(!jail.base.join("upstream-record").exists());
}

#[tokio::test]
async fn gh_shim_attached_harness_setting_overrides_a_top_level_off() {
    let mut jail = Jail::start_with_layout_and_env(
        None,
        None,
        true,
        "strict",
        false,
        false,
        |base, command| {
            worker_gh_read::configure(base, command);
            let config = base.join("xdg/config/cortexkit/aft.jsonc");
            let mut value: Value =
                serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
            value["github"] = json!({"shim":false});
            value["harnesses"] = json!({"opencode":{"github":{"shim":true}}});
            std::fs::write(config, serde_json::to_vec(&value).unwrap()).unwrap();
        },
    )
    .await;
    jail.bind_head_for_harness(jail.base.clone(), "opencode")
        .await;
    let reply = jail.tool_reply_on_channel(2, "bash", json!({"description":"Check the harness setting", "command":"test \"$AFT_GH_SHIM_ENABLED\" = 1 && printf 'HARNESS_ENABLED'"})).await;
    let text = model_text(&reply);
    assert!(text.contains("HARNESS_ENABLED"), "{text}");
}
