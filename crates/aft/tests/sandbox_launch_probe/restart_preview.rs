use super::*;
use aft::bash_background::persistence::{read_task_at, resolve_task, ResolvedTask};
use aft::bash_background::registry::{BgTaskRegistry, BgTaskSnapshot};

pub(super) const TAIL: &str = "after-restart";
const REPORT: &str = "secret values aren't available after the daemon restarted";
pub(super) const WAIT: &str =
    "printf '%512s\\n' before; while [ ! -e release ]; do /bin/sleep .02; done";

pub(super) fn wait_for(what: &str, ready: impl FnMut() -> bool) {
    wait_for_within(what, Duration::from_secs(8), ready);
}

fn wait_for_within(what: &str, limit: Duration, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + limit;
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn plain_fixture() -> Fixture {
    let mut f = Fixture::new();
    f.notify = true;
    f.executable("added-cli", "exit 0");
    f.ctx.update_config(|cfg| {
        cfg.sandbox.profile.head = SandboxMode::Credentials;
    });
    f
}

pub(super) fn fixture(session: &str) -> Fixture {
    let f = plain_fixture();
    register_mask(
        f.ctx.bash_background(),
        &f,
        session,
        '0',
        b"prior-sign-in-value",
    );
    f
}

fn register_mask(registry: &BgTaskRegistry, f: &Fixture, session: &str, digit: char, value: &[u8]) {
    let scope = serde_json::from_value(serde_json::json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
        "ref": session, "scope_epoch": 1, "kind": "head", "owner_authorized": true
    }))
    .unwrap();
    let dir = aft::bash_background::persistence::session_tasks_dir(&f.storage, session);
    registry.set_local_secret_scrubbing(true);
    registry
        .register_local_secret_mask_in(
            session,
            &scope,
            &digit.to_string().repeat(32),
            value,
            Some(&dir),
        )
        .unwrap();
}

fn unused_door() -> Decision {
    Arc::new(|_, _| panic!("the command did not call a listed program"))
}

pub(super) fn running(f: &Fixture, session: &str, script: &str, door: Decision) -> ResolvedTask {
    running_capture(f, session, script, door, true)
}

pub(super) fn running_capture(
    f: &Fixture,
    session: &str,
    script: &str,
    door: Decision,
    has_reader: bool,
) -> ResolvedTask {
    let response = f.spawn_for_session(session, script, Some(door), Default::default());
    assert!(response.success, "{response:?}");
    let id = response.data["task_id"].as_str().unwrap();
    let layout = resolve_task(&f.storage, session, id).unwrap();
    let saved = read_task_at(&layout).unwrap();
    assert!(saved.sandbox_native);
    assert_eq!(
        layout.paths.control_dir.join("output-reader").is_file(),
        has_reader
    );
    assert!(saved.program_door_results.is_some());
    wait_for("first output", || {
        fs::metadata(&layout.paths.stdout).is_ok_and(|file| file.len() > 0)
    });
    layout
}

pub(super) fn replay(f: &Fixture, session: &str) -> BgTaskRegistry {
    let replacement = BgTaskRegistry::default();
    replacement.replay_session(&f.storage, session).unwrap();
    replacement
}

pub(super) fn assert_previews(
    f: &Fixture,
    registry: &BgTaskRegistry,
    session: &str,
    id: &str,
    visible: bool,
) {
    let status = check_previews(f, registry, session, id, visible);
    assert_eq!(status.exit_code, Some(0), "{status:?}");
}

pub(super) fn check_previews(
    f: &Fixture,
    registry: &BgTaskRegistry,
    session: &str,
    id: &str,
    visible: bool,
) -> BgTaskSnapshot {
    let status = || {
        registry
            .status(id, session, Some(&f.project), Some(&f.storage), 16384)
            .unwrap()
    };
    wait_for_within("finished task", Duration::from_secs(20), || {
        status().info.status.is_terminal()
    });
    let status = status();
    let watch = {
        let mut snapshot: BgTaskSnapshot = status.clone();
        registry.apply_terminal_watch_preview(session, &mut snapshot);
        snapshot.output_preview
    };
    let mut notice = None;
    wait_for("pending completion notice", || {
        notice = registry
            .pending_completions_for_session(session)
            .into_iter()
            .find(|item| item.task_id == id);
        notice.is_some()
    });
    for (surface, preview) in [
        ("status", status.output_preview.as_str()),
        ("watch", watch.as_str()),
        (
            "completion",
            notice.as_ref().unwrap().output_preview.as_str(),
        ),
    ] {
        assert_eq!(preview.contains(TAIL), visible, "{surface}: {preview}");
        assert_eq!(preview.contains(REPORT), !visible, "{surface}: {preview}");
    }
    status
}

#[test]
fn native_restart_preview_balanced_without_a_program_start() {
    skip_if_landlock_absent!();
    let f = fixture(SESSION);
    let layout = running(&f, SESSION, &format!("{WAIT}; echo {TAIL}"), unused_door());
    assert_eq!(
        read_task_at(&layout).unwrap().program_door_results,
        Some(Vec::new())
    );
    f.ctx.bash_background().detach();
    let replacement = replay(&f, SESSION);
    fs::write(f.project.join("release"), "").unwrap();
    assert_previews(&f, &replacement, SESSION, &layout.paths.task_id, true);
    replacement.shutdown();
}

#[test]
fn native_restart_preview_balanced_plain_capture() {
    skip_if_landlock_absent!();
    for older_record in [false, true] {
        let f = plain_fixture();
        let layout = running_capture(
            &f,
            SESSION,
            &format!("{WAIT}; echo {TAIL}"),
            unused_door(),
            false,
        );
        let metadata = read_task_at(&layout).unwrap();
        assert_eq!(metadata.program_door_results, Some(Vec::new()));
        assert_eq!(metadata.completion_has_secret_placeholders, Some(false));
        assert_eq!(metadata.completion_has_non_ticket_env_secrets, Some(false));
        f.ctx.bash_background().detach();
        if older_record {
            drop_door_password_field(&layout);
        }
        let replacement = replay(&f, SESSION);
        fs::write(f.project.join("release"), "").unwrap();
        assert_previews(
            &f,
            &replacement,
            SESSION,
            &layout.paths.task_id,
            !older_record,
        );
        replacement.shutdown();
    }
}

#[test]
fn native_restart_preview_balanced_after_docker_without_a_password() {
    skip_if_landlock_absent!();
    let f = fixture(SESSION);
    f.executable("docker", "echo docker-started");
    f.ctx.update_config(|cfg| {
        cfg.sandbox
            .programs
            .insert("docker".into(), SandboxProgramPolicy::Ask);
    });
    let layout = running(
        &f,
        SESSION,
        &format!("docker ps || exit; {WAIT}; echo {TAIL}"),
        door_decision::approve_once(&f),
    );
    let starts = read_task_at(&layout).unwrap().program_door_results.unwrap();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].shown_call, "docker ps");
    assert!(fs::read_to_string(&layout.paths.stdout)
        .unwrap()
        .contains("docker-started"));
    f.ctx.bash_background().detach();
    let replacement = replay(&f, SESSION);
    fs::write(f.project.join("release"), "").unwrap();
    assert_previews(&f, &replacement, SESSION, &layout.paths.task_id, true);
    replacement.shutdown();
}

#[test]
fn native_restart_preview_balanced_withholds_after_a_new_session_mask() {
    skip_if_landlock_absent!();
    let f = fixture(SESSION);
    let layout = running(
        &f,
        SESSION,
        &format!("{WAIT}; echo {TAIL}; /bin/cat release"),
        unused_door(),
    );
    f.ctx.bash_background().detach();
    assert!(layout.paths.control_dir.join("restart-preview").is_file());
    let replacement = replay(&f, SESSION);
    assert!(!layout.paths.control_dir.join("restart-preview").exists());
    register_mask(&replacement, &f, SESSION, '1', b"new-session-secret");
    fs::write(f.project.join("release"), "new-session-secret\n").unwrap();
    assert_previews(&f, &replacement, SESSION, &layout.paths.task_id, false);
    assert!(fs::read_to_string(&layout.paths.stdout)
        .unwrap()
        .contains("new-session-secret"));
    replacement.shutdown();
}

#[test]
fn native_restart_preview_balanced_withholds_after_reader_death() {
    skip_if_landlock_absent!();
    let f = fixture(SESSION);
    let layout = running(&f, SESSION, &format!("echo {TAIL}; {WAIT}"), unused_door());
    let pid = aft::local_secret::scrub::last_reader_pid_for_test();
    assert!(pid > 1);
    f.ctx.bash_background().detach();
    // The test shell still holds the reader's pipe open while it waits for release.
    assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
    let replacement = replay(&f, SESSION);
    fs::write(f.project.join("release"), "").unwrap();
    assert_previews(&f, &replacement, SESSION, &layout.paths.task_id, false);
    replacement.shutdown();
}

fn drop_door_password_field(layout: &ResolvedTask) {
    let mut json: serde_json::Value =
        serde_json::from_slice(&fs::read(&layout.paths.json).unwrap()).unwrap();
    assert_eq!(
        json.as_object_mut()
            .unwrap()
            .remove("program_door_may_have_password"),
        Some(false.into())
    );
    fs::write(&layout.paths.json, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(read_task_at(layout).unwrap().program_door_results.is_some());
}

#[test]
fn native_restart_preview_balanced_withholds_without_door_password_evidence() {
    skip_if_landlock_absent!();
    let f = fixture(SESSION);
    let layout = running(&f, SESSION, &format!("{WAIT}; echo {TAIL}"), unused_door());
    f.ctx.bash_background().detach();
    assert!(layout.paths.control_dir.join("restart-preview").is_file());
    drop_door_password_field(&layout);
    let replacement = replay(&f, SESSION);
    fs::write(f.project.join("release"), "").unwrap();
    assert_previews(&f, &replacement, SESSION, &layout.paths.task_id, false);
    replacement.shutdown();
}

#[test]
fn native_restart_preview_balanced_replays_an_undelivered_notice_for_a_finished_command() {
    skip_if_landlock_absent!();
    for older_rewrite in [false, true] {
        let f = fixture(SESSION);
        let (id, _) = f.launch(&format!("echo {TAIL}"), Some(unused_door()));
        let original = f.ctx.bash_background();
        assert_previews(&f, original, SESSION, &id, true);
        let layout = resolve_task(&f.storage, SESSION, &id).unwrap();
        assert!(read_task_at(&layout)
            .unwrap()
            .completion_preview
            .unwrap()
            .output_preview
            .contains(TAIL));
        original.detach();
        if older_rewrite {
            // An older daemon can load the task but does not write the new field back.
            drop_door_password_field(&layout);
        }
        let replacement = replay(&f, SESSION);
        assert_previews(&f, &replacement, SESSION, &id, !older_rewrite);
        replacement.shutdown();
    }
}
