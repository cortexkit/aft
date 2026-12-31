use super::*;
use restart_preview::{
    assert_previews, fixture, plain_fixture, replay, running, running_capture, wait_for, TAIL, WAIT,
};

const SESSION: &str = "sudo-password-restart";
static ANSWER_AFTER_DETACH: Mutex<Option<HeldAnswer>> = Mutex::new(None);
static UNEXPECTED_ASKS: AtomicUsize = AtomicUsize::new(0);

pub(super) async fn observe_password_request(command: &str) {
    if command.ends_with("restart-pending") {
        let (filed, yes) = ANSWER_AFTER_DETACH.lock().unwrap().take().unwrap();
        filed.send(()).unwrap();
        let _ = yes.await;
    }
    if command.ends_with("restart-no-ask") || command.ends_with("restart-storage-error") {
        UNEXPECTED_ASKS.fetch_add(1, Ordering::Relaxed);
    }
}

fn may_have_password(layout: &aft::bash_background::persistence::ResolvedTask) -> bool {
    let record: serde_json::Value =
        serde_json::from_slice(&fs::read(&layout.paths.json).unwrap()).unwrap();
    record["program_door_may_have_password"].as_bool().unwrap()
}

#[test]
fn native_restart_preview_password_already_delivered_through_sudo() {
    skip_if_landlock_absent!();
    let session = "sudo-password-restart-delivered";
    for has_reader in [false, true] {
        let f = if has_reader {
            fixture(session)
        } else {
            plain_fixture()
        };
        let (handler, _installed, _keep) = password_door(&f, session, SandboxMode::Credentials);
        let layout = running_capture(
            &f,
            session,
            &format!(
                "sudo /bin/echo approved </dev/null; echo sudo-status:$?; {WAIT}; echo {TAIL}"
            ),
            handler,
            has_reader,
        );
        assert_eq!(
            fs::read_to_string(f.project.join("starts")).unwrap(),
            "received only the password\n"
        );
        assert!(may_have_password(&layout));
        f.ctx.bash_background().detach();
        assert!(!layout.paths.control_dir.join("restart-preview").exists());
        let replacement = replay(&f, session);
        fs::write(f.project.join("release"), "").unwrap();
        assert_previews(&f, &replacement, session, &layout.paths.task_id, false);
        replacement.shutdown();
    }
}

#[test]
fn native_restart_preview_password_answer_arrives_while_the_daemon_is_down() {
    skip_if_landlock_absent!();
    let f = fixture(SESSION);
    let (handler, _installed, _keep) = password_door(&f, SESSION, SandboxMode::Credentials);
    let (filed, waiting) = std::sync::mpsc::channel();
    let (yes, held) = tokio::sync::oneshot::channel();
    *ANSWER_AFTER_DETACH.lock().unwrap() = Some((filed, held));
    let layout = running(
        &f, SESSION,
        &format!("printf '%512s\\n' before; sudo /bin/echo restart-pending </dev/null; echo sudo-status:$?; {WAIT}; echo {TAIL}"),
        handler,
    );
    waiting.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        may_have_password(&layout),
        "the request left before the task was marked"
    );
    f.ctx.bash_background().detach();
    assert!(!layout.paths.control_dir.join("restart-preview").exists());
    // The approval transport can still return an answer while the daemon is detaching.
    let _ = yes.send(());
    fs::write(f.project.join("release"), "").unwrap();
    let replacement = replay(&f, SESSION);
    assert_previews(&f, &replacement, SESSION, &layout.paths.task_id, false);
    assert!(
        !f.project.join("starts").exists(),
        "sudo received the password"
    );
    replacement.shutdown();
}

#[test]
fn native_restart_preview_password_request_after_the_checkpoint_does_not_start() {
    skip_if_landlock_absent!();
    let session = "sudo-password-restart-after-checkpoint";
    let f = fixture(session);
    let (handler, _installed, _keep) = password_door(&f, session, SandboxMode::Credentials);
    let layout = running(
        &f,
        session,
        &format!(
            "{WAIT}; sudo /bin/echo restart-no-ask </dev/null; echo sudo-status:$?; echo {TAIL}"
        ),
        handler,
    );
    assert!(!may_have_password(&layout));
    f.ctx.bash_background().detach();
    assert!(layout.paths.control_dir.join("restart-preview").is_file());
    fs::write(f.project.join("release"), "").unwrap();
    let replacement = replay(&f, session);
    assert_previews(&f, &replacement, session, &layout.paths.task_id, true);
    assert!(!f.project.join("starts").exists());
    assert_eq!(UNEXPECTED_ASKS.load(Ordering::Relaxed), 0);
    replacement.shutdown();
}

#[test]
fn native_restart_preview_password_request_is_refused_when_the_record_cannot_be_written() {
    skip_if_landlock_absent!();
    let session = "sudo-password-restart-storage-error";
    let f = fixture(session);
    let (handler, _installed, _keep) = password_door(&f, session, SandboxMode::Credentials);
    let layout = running(
        &f, session,
        &format!("{WAIT}; sudo /bin/echo restart-storage-error </dev/null; echo $? > refused; while [ ! -e done ]; do /bin/sleep .02; done"),
        handler,
    );
    let saved = layout.paths.json.with_extension("backup");
    fs::rename(&layout.paths.json, &saved).unwrap();
    fs::create_dir(&layout.paths.json).unwrap();
    fs::write(f.project.join("release"), "").unwrap();
    wait_for("sudo refusal", || {
        fs::read_to_string(f.project.join("refused")).is_ok_and(|s| !s.is_empty())
    });
    assert_eq!(
        fs::read_to_string(f.project.join("refused")).unwrap(),
        "126\n"
    );
    assert_eq!(UNEXPECTED_ASKS.load(Ordering::Relaxed), 0);
    fs::remove_dir(&layout.paths.json).unwrap();
    fs::rename(saved, &layout.paths.json).unwrap();
    fs::write(f.project.join("done"), "").unwrap();
    f.finish_for_session(&layout.paths.task_id, session);
}
