use super::*;
use aft::bash_background::persistence::{read_task_at, resolve_task};
use aft::bash_background::registry::BgTaskRegistry;

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn fixture() -> Fixture {
    let f = Fixture::new();
    f.executable("added-cli", "exit 0");
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
    });
    let scope = serde_json::from_value(serde_json::json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
        "ref": SESSION, "scope_epoch": 1, "kind": "head", "owner_authorized": true
    }))
    .unwrap();
    let registry = f.ctx.bash_background();
    // Install a session mask, without supplying any key to the test command.
    registry.set_local_secret_scrubbing(true);
    registry
        .register_local_secret_mask(SESSION, &scope, &"0".repeat(32), b"prior-sign-in-value")
        .unwrap();
    f
}

#[test]
fn native_restart_preview_balanced_without_a_program_start() {
    skip_if_landlock_absent!();
    let f = fixture();
    let unused: Decision = Arc::new(|_, _| panic!("the command did not call a listed program"));
    let (id, _) = f.launch(
        "printf '%512s\n' before; while [ ! -e release ]; do sleep .02; done; echo after-restart",
        Some(unused),
    );
    let layout = resolve_task(&f.storage, SESSION, &id).unwrap();
    let saved = read_task_at(&layout).unwrap();
    assert!(saved.sandbox_native);
    assert!(layout.paths.control_dir.join("output-reader").is_file());
    assert_eq!(saved.program_door_results, Some(Vec::new()));
    wait_for("first output", || {
        fs::metadata(&layout.paths.stdout).is_ok_and(|file| file.len() > 0)
    });

    f.ctx.bash_background().detach();
    let replacement = BgTaskRegistry::default();
    replacement.replay_session(&f.storage, SESSION).unwrap();
    fs::write(f.project.join("release"), "").unwrap();
    wait_for("finished task", || {
        replacement
            .status(&id, SESSION, Some(&f.project), Some(&f.storage), 16384)
            .unwrap()
            .info
            .status
            .is_terminal()
    });
    let status = replacement
        .status(&id, SESSION, Some(&f.project), Some(&f.storage), 16384)
        .unwrap();
    assert_eq!(status.exit_code, Some(0));
    assert!(status.output_preview.contains("after-restart"), "{status:?}");
    replacement.shutdown();
}
