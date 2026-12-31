use super::*;

const SESSION: &str = "spawn-contract";
const ORIGINAL: &str = "opaque-fixture-value-6281";
const LATE: &str = "late-sign-in-value-7284";
const TOKEN: &str = "ghp_abcdefghijklmnopqrstuvwxyzABCDEFGHIJ";
const WITHHELD: &str = "secret values aren't available after the daemon restarted";

struct Fixture {
    root: tempfile::TempDir,
    task: String,
    paths: TaskPaths,
    reader: u32,
    mask: String,
}

impl Fixture {
    fn new() -> Self {
        Self::with_comment("{{ck-secret:fixture}}")
    }

    fn with_comment(comment: &str) -> Self {
        use crate::local_secret::scrub::LAST_READER_PID;
        let root = tempfile::tempdir().unwrap();
        let original = BgTaskRegistry::default();
        let mask = register(&original, root.path(), ORIGINAL, '0');
        fs::write(root.path().join("approved"), ORIGINAL).unwrap();
        fs::write(root.path().join("shaped"), TOKEN).unwrap();
        let task = spawn(
            &original,
            root.path(),
            &format!(
                "{}{}{} # {comment}",
                "printf 'preview-before%512s\\n' ' '; cat approved; printf '\\n'; cat shaped; printf '\\n'; ",
                "while [ ! -f release ]; do sleep 0.02; done; ",
                "if [ -f late ]; then cat late; printf '\\n'; fi; printf 'preview-after\\n'",
            ),
            true,
        );
        let paths = original.task(&task).unwrap().paths.clone();
        assert_eq!(
            super::super::super::persistence::read_task(&paths.json)
                .unwrap()
                .completion_has_secret_placeholders,
            Some(comment.contains("ck-secret"))
        );
        let reader = LAST_READER_PID.get();
        assert!(reader > 0);
        wait_for("reader saved the first output", || {
            fs::metadata(&paths.stdout).is_ok_and(|file| file.len() > 0)
        });
        original.detach();
        assert!(paths.control_dir.join("restart-preview").is_file());
        Self {
            root,
            task,
            paths,
            reader,
            mask,
        }
    }

    fn replay(&self, registry: &BgTaskRegistry) {
        registry.replay_session(self.root.path(), SESSION).unwrap();
    }

    fn previews(&self, registry: &BgTaskRegistry) -> (String, String) {
        fs::write(self.root.path().join("release"), b"").unwrap();
        wait_done(registry, &self.task);
        let status = registry
            .status(
                &self.task,
                SESSION,
                Some(self.root.path()),
                Some(self.root.path()),
                8192,
            )
            .unwrap();
        let mut completion = None;
        wait_for("completion notice arrived", || {
            completion = registry
                .drain_completions_for_session(Some(SESSION))
                .into_iter()
                .find(|notice| notice.task_id == self.task);
            completion.is_some()
        });
        let notice = super::super::super::notice_text::completion(
            &serde_json::to_value(completion.unwrap()).unwrap(),
        );
        (status.output_preview, notice)
    }

    fn assert_withheld(&self, registry: &BgTaskRegistry) {
        let (status, notice) = self.previews(registry);
        for preview in [status, notice] {
            assert!(preview.contains(WITHHELD), "{preview}");
            assert!(!preview.contains("preview-before"));
            assert!(!preview.contains(LATE));
        }
    }
}

fn wait_for(gate: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "fixture timed out before {gate}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn register(registry: &BgTaskRegistry, storage: &Path, value: &str, digit: char) -> String {
    registry.set_local_secret_scrubbing(true);
    let scope = serde_json::from_value(serde_json::json!({
        "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
        "ref": "preview-head", "scope_epoch": 1, "kind": "head", "owner_authorized": true
    }))
    .unwrap();
    let folder = super::super::super::persistence::session_tasks_dir(storage, SESSION);
    let id = digit.to_string().repeat(32);
    registry
        .register_local_secret_mask_in(SESSION, &scope, &id, value.as_bytes(), Some(&folder))
        .unwrap()
}

#[test]
fn restart_capture_preview_shows_only_masked_output_after_orderly_end() {
    let (_, logs) = crate::logging::capture_log_lines(|| {
        let fixture = Fixture::new();
        let replacement = BgTaskRegistry::default();
        fixture.replay(&replacement);
        let (status, notice) = fixture.previews(&replacement);
        for preview in [status, notice] {
            assert!(preview.contains("preview-after"), "{preview}");
            assert!(preview.contains(&fixture.mask), "{preview}");
            assert!(!preview.contains(ORIGINAL));
            assert!(!preview.contains(TOKEN));
        }
        let output = fs::read_to_string(&fixture.paths.stdout).unwrap();
        assert!(output.contains(&fixture.mask));
        assert!(
            output.contains(TOKEN),
            "exercise ordinary shape masking above"
        );
        assert!(!output.contains(ORIGINAL));
        assert!(!fs::read_to_string(&fixture.paths.json)
            .unwrap()
            .contains(ORIGINAL));
        replacement.shutdown();
    });
    assert!(logs.iter().all(|line| !line.contains(ORIGINAL)));
}

#[test]
fn restart_capture_preview_withheld_if_the_reader_died() {
    let fixture = Fixture::new();
    assert_eq!(
        unsafe { libc::kill(fixture.reader as i32, libc::SIGKILL) },
        0
    );
    let replacement = BgTaskRegistry::default();
    fixture.replay(&replacement);
    fixture.assert_withheld(&replacement);
    replacement.shutdown();
}

#[test]
fn restart_capture_preview_withheld_without_the_launchers_checkpoint() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.paths.control_dir.join("restart-preview")).unwrap();
    let replacement = BgTaskRegistry::default();
    fixture.replay(&replacement);
    fixture.assert_withheld(&replacement);
    replacement.shutdown();
}

#[test]
fn restart_capture_preview_withheld_after_a_late_sign_in_for_another_command() {
    for recover_before_sign_in in [true, false] {
        let fixture = Fixture::new();
        let middle = BgTaskRegistry::default();
        if recover_before_sign_in {
            fixture.replay(&middle);
        }
        // Approval registers the new value before handing it to a second
        // command, even if the older command has not yet been replayed.
        register(&middle, fixture.root.path(), LATE, '1');
        fs::write(fixture.root.path().join("late"), LATE).unwrap();
        let other = spawn(&middle, fixture.root.path(), "cat late", true);
        wait_done(&middle, &other);
        if recover_before_sign_in {
            fixture.assert_withheld(&middle);
        } else {
            assert!(middle.task(&fixture.task).is_none());
            middle.detach();
            let last = BgTaskRegistry::default();
            fixture.replay(&last);
            fixture.assert_withheld(&last);
            assert!(fs::read_to_string(&fixture.paths.stdout)
                .unwrap()
                .contains(LATE));
            last.shutdown();
        }
        middle.shutdown();
    }
}

#[test]
fn restart_capture_preview_is_not_checkpointed_again_by_recovery() {
    let fixture = Fixture::new();
    let middle = BgTaskRegistry::default();
    fixture.replay(&middle);
    assert!(!fixture.paths.control_dir.join("restart-preview").exists());
    middle.detach();
    let last = BgTaskRegistry::default();
    fixture.replay(&last);
    fixture.assert_withheld(&last);
    last.shutdown();
}

#[test]
fn restart_capture_preview_stays_for_a_command_that_ended_before_the_restart() {
    for (command, stop) in [
        ("printf 'ended-before\\n'", false),
        // The reader holds the end of the output back until more follows.
        ("printf 'ended-before%512s\\n' ' '; sleep 60", true),
    ] {
        let root = tempfile::tempdir().unwrap();
        let original = BgTaskRegistry::default();
        register(&original, root.path(), ORIGINAL, '0');
        let task = spawn(&original, root.path(), command, true);
        let paths = original.task(&task).unwrap().paths.clone();
        if stop {
            wait_for("the reader saved the output", || {
                fs::metadata(&paths.stdout).is_ok_and(|file| file.len() > 0)
            });
            original.kill(&task, SESSION).unwrap();
        }
        wait_done(&original, &task);
        original.detach();
        let record = super::super::super::persistence::read_task(&paths.json).unwrap();
        assert!(record.detached_output);
        assert_eq!(record.status == BgTaskStatus::Killed, stop);

        let replacement = BgTaskRegistry::default();
        replacement.replay_session(root.path(), SESSION).unwrap();
        let status = replacement
            .status(&task, SESSION, Some(root.path()), Some(root.path()), 8192)
            .unwrap();
        assert!(
            status.output_preview.contains("ended-before"),
            "stopped={stop}: {}",
            status.output_preview
        );
        replacement.shutdown();
    }
}

/// The middle process approves a secret that the first one's reader never
/// learned of, sees the command end, and restarts as well.
#[test]
fn restart_capture_preview_stays_withheld_after_a_second_restart() {
    let fixture = Fixture::with_comment("no saved key");
    let middle = BgTaskRegistry::default();
    fixture.replay(&middle);
    register(&middle, fixture.root.path(), LATE, '1');
    fs::write(fixture.root.path().join("late"), LATE).unwrap();
    fixture.assert_withheld(&middle);
    middle.detach();

    let last = BgTaskRegistry::default();
    fixture.replay(&last);
    let root = Some(fixture.root.path());
    let status = last
        .status(&fixture.task, SESSION, root, root, 8192)
        .unwrap();
    assert!(fs::read_to_string(&fixture.paths.stdout)
        .unwrap()
        .contains(LATE));
    assert!(
        status.output_preview.contains(WITHHELD),
        "{}",
        status.output_preview
    );
    assert!(!status.output_preview.contains(LATE));
    last.shutdown();
}
