use super::fixture::{ensure_git_fixture, launch, terminal};
use super::*;
use crate::agent_child_env::managed_chat;
use crate::bash_background::{BashShell, HardKill, TaskRegistryAccess};
use crate::config::{Config, SandboxMode};
use crate::exec_remote::wire_fixture::{daemon, Script};
use crate::sandbox_spawn::policy_fixture::SandboxFixture;

#[tokio::test]
async fn managed_chat_runon_keeps_wire_environment_and_disclosure_unchanged() {
    for (explicit, script) in [(true, Script::Utf8), (false, Script::KnownRefused)] {
        let daemon = daemon(script, "exec-remote/v1").await;
        let dir = tempfile::tempdir().unwrap();
        ensure_git_fixture(dir.path());
        let mut config = Config {
            project_root: Some(dir.path().into()),
            ..Default::default()
        };
        config.sandbox.profile.head = SandboxMode::Off;
        let ctx = SandboxFixture::new(config);
        let mut remote = launch(daemon.connection.clone());
        remote.explicit_runon = explicit;
        let reply = managed_chat::with_route(true, || {
            crate::bash_background::spawn(
                "request",
                "session",
                "printf 'mark=%s\\n' \"${CORTEXKIT_MANAGED_CHAT-unset}\"",
                BashShell::Bash,
                resolve_posix_shell(),
                Some(dir.path().into()),
                Some(HashMap::from([("BUILD_LABEL".into(), "fixture".into())])),
                HardKill::After(Duration::from_secs(30)),
                &ctx,
                false,
                false,
                false,
                false,
                24,
                80,
                Vec::new(),
                false,
                None,
                Some(remote),
            )
        });
        assert!(reply.success, "{reply:?}");
        let task = reply.data["task_id"].as_str().unwrap();
        let done = terminal(ctx.bash_background(), task).await;
        assert!(!done.output_preview.contains(managed_chat::ENV), "{done:?}");
        assert_eq!(
            done.output_preview.contains("mark=1"),
            !explicit,
            "{done:?}"
        );
        let log = daemon.log.lock().unwrap();
        let env = &log
            .iter()
            .find(|(_, body)| body["method"] == "exec.run")
            .unwrap()
            .1["params"]["env"];
        assert!(env.get(managed_chat::ENV).is_none(), "{env:?}");
        assert_eq!(env["BUILD_LABEL"], "fixture");
    }
}
