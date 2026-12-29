use super::*;
use subc_protocol::scope::{ScopeKind, ScopeStamp};

fn scope(kind: ScopeKind, run: Option<&str>, flow: Option<&str>) -> ScopeStamp {
    let mut stamp = ScopeStamp::new(
        Principal::Reserved {
            module_id: "prefrontal".into(),
        },
        "chat-scope",
        1,
        kind,
    )
    .with_owner_authorized(true);
    stamp.attributes.run_id = run.map(str::to_owned);
    stamp.attributes.flow_id = flow.map(str::to_owned);
    stamp
}

#[tokio::test]
async fn managed_chat_scope_reaches_foreground_background_and_pty_commands() {
    // Give only this test process an inherited mark, not unrelated shell tests.
    const AMBIENT: &str = "ambient-subc-test";
    if std::env::var("CORTEXKIT_MANAGED_CHAT").as_deref() != Ok(AMBIENT) {
        let (_, module) = module_path!().split_once("::").unwrap();
        let name =
            format!("{module}::managed_chat_scope_reaches_foreground_background_and_pty_commands");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env("CORTEXKIT_MANAGED_CHAT", AMBIENT)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    for (label, stamp, background, pty, expected) in [
        (
            "head",
            Some(scope(ScopeKind::Head, None, None)),
            false,
            false,
            "1",
        ),
        (
            "worker",
            Some(scope(ScopeKind::Worker, None, None)),
            true,
            false,
            "1",
        ),
        (
            "code-mode",
            Some(scope(ScopeKind::Ephemeral, Some("run"), None)),
            false,
            false,
            "1",
        ),
        (
            "flow",
            Some(scope(ScopeKind::Ephemeral, None, Some("flow"))),
            false,
            true,
            "1",
        ),
        ("direct", None, false, false, "unset"),
        (
            "other-ephemeral",
            Some(scope(ScopeKind::Ephemeral, None, None)),
            false,
            false,
            "unset",
        ),
    ] {
        let (_dir, root) = super::super::test_support::test_root(label);
        let storage = tempfile::tempdir().unwrap();
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(root.as_path().into());
            config.storage_dir = Some(storage.path().into());
            config.experimental_bash_background = true;
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(root.clone(), ctx));
        let (tx, mut rx) = mpsc::channel(8);
        let (touch, _touch_rx) = mpsc::channel(8);
        submit_deferred_bash(
            false,
            &executor,
            &tx,
            &touch,
            &Arc::new(DispatchPathMetrics::new()),
            |req, ctx| crate::commands::bash::handle(&req, ctx),
            root.clone(),
            root.as_path().into(),
            "same-harness-session".into(),
            label.into(),
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            1,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            json!({
                "command": "printf '%s' \"${CORTEXKIT_MANAGED_CHAT-unset}\" > mark",
                "env": {"CORTEXKIT_MANAGED_CHAT": "fake"},
                "background": background, "pty": pty, "timeout": 5000,
            }),
            Default::default(),
            BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: stamp,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            },
            BindTrust::FirstParty,
            crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
                trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
                route_channel: 1,
                route_epoch: 1,
                project_root: root.as_path().into(),
                harness: "opencode".into(),
                session_id: "same-harness-session".into(),
                principal_id: Some("direct".into()),
            },
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            false,
            false,
            super::super::remote_policy::RemoteSource::None,
            Instant::now(),
        );
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert!(
            response.success
                && response.data["exit_code"]
                    .as_i64()
                    .is_none_or(|code| code == 0),
            "{label}: {response:?}"
        );
        let mark = root.as_path().join("mark");
        let value = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Ok(value) = std::fs::read_to_string(&mark) {
                    if !value.is_empty() {
                        break value;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{label}: command did not write the mark: {response:?}"));
        assert_eq!(value, expected, "{label}");
    }
}
