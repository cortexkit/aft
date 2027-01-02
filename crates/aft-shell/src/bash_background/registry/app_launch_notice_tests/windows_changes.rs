use super::*;
use crate::bash_background::closed_login::{ClosedLogins, EscapeAdvice};
use crate::bash_background::sandbox_refusal::{append_notices, windows_changes::AtLaunch};

#[test]
fn windows_changes_refusal_requires_a_completed_local_sandbox_and_a_protected_path() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    let buffer = BgBuffer::registered(&task.paths, BgMode::Pipes);
    let found = |metadata: &PersistedTask, code, windows| {
        Found::search_on_host(metadata, code, &buffer, &Enforced::default(), windows)
    };
    let home = "C:/Users/Example Person";
    let cwd = format!("{home}/Documents/Project");
    metadata.sandbox_native = true;
    metadata.app_launch_denied = true;
    metadata.windows_change_scope = Some(AtLaunch {
        home: home.to_owned(),
        protected: vec![format!("{home}/Documents")],
        writable: vec![cwd.clone()],
    });
    // The failed edit inside the project was not a refusal from this rule.
    std::fs::write(
        &task.paths.stderr,
        format!("Access to the path '{cwd}/a.txt' is denied.\n"),
    )
    .unwrap();
    assert!(found(&metadata, Some(1), true)
        .windows_change_refusal
        .is_none());

    // A chain can end successfully after a diagnostic about its earlier edit.
    std::fs::write(
        &task.paths.stderr,
        format!("Access to the path '{home}/Documents/a.txt' is denied.\n"),
    )
    .unwrap();
    assert!(found(&metadata, Some(0), true)
        .windows_change_refusal
        .is_some());
    assert!(found(&metadata, Some(1), true)
        .windows_change_refusal
        .is_some());
    assert!(found(&metadata, None, true)
        .windows_change_refusal
        .is_none());
    assert!(found(&metadata, Some(1), false)
        .windows_change_refusal
        .is_none());
    metadata.sandbox_native = false;
    assert!(found(&metadata, Some(1), true)
        .windows_change_refusal
        .is_none());
    metadata.sandbox_native = true;
    std::fs::write(&task.paths.stderr, "All done.\n").unwrap();
    assert!(found(&metadata, Some(0), true)
        .windows_change_refusal
        .is_none());
}

#[test]
fn windows_changes_refusal_is_persisted_and_renders_once_above_the_trailer() {
    let registry = BgTaskRegistry::default();
    let dir = tempfile::tempdir().unwrap();
    let task = lifecycle_running_fixture(&registry, &dir);
    let mut metadata = task.lock_state().unwrap().metadata.clone();
    let buffer = BgBuffer::registered(&task.paths, BgMode::Pipes);
    metadata.sandbox_native = true;
    metadata.app_launch_denied = true;
    metadata.completion_has_secret_placeholders = Some(false);
    metadata.completion_has_env_secrets = Some(false);
    let home = "C:/Users/Example Person";
    metadata.windows_change_scope = Some(AtLaunch {
        home: home.to_owned(),
        protected: vec![format!("{home}/Documents")],
        writable: Vec::new(),
    });
    let diagnostic = format!("Access to the path '{home}/Documents/a.txt' is denied.\n");
    std::fs::write(&task.paths.stderr, &diagnostic).unwrap();

    for offered in [false, true] {
        let escape_advice = EscapeAdvice::from_schema(true, Some(offered));
        metadata.closed_logins = Some(ClosedLogins {
            escape_advice,
            ..ClosedLogins::default()
        });
        Found::search_on_host(&metadata, Some(1), &buffer, &Enforced::default(), true)
            .save(&mut metadata);
        write_task(&task.paths.json, &metadata).unwrap();
        let snapshot = terminal_metadata_snapshot(read_task(&task.paths.json).unwrap());
        let mut output = format!("{diagnostic}TRAILER");
        for _ in 0..2 {
            append_notices(
                &mut output,
                false,
                escape_advice,
                None,
                false,
                None,
                snapshot.windows_change_refusal.as_ref(),
                None,
                None,
                None,
                Some("TRAILER"),
            );
        }
        const EXPECTED: &str = "AFT's sandbox keeps commands from changing files outside the project: ~/Documents/a.txt.";
        assert_eq!(output.matches(EXPECTED).count(), 1, "{output}");
        assert_eq!(output.contains("escape_sandbox"), offered, "{output}");
        assert!(output.ends_with("\nTRAILER"), "{output}");
        assert_eq!(
            std::fs::read_to_string(&task.paths.stderr).unwrap(),
            diagnostic
        );
    }

    metadata.completion_has_env_secrets = Some(true);
    Found::search_on_host(&metadata, Some(1), &buffer, &Enforced::default(), true)
        .save(&mut metadata);
    let refusal = serde_json::to_string(&metadata.windows_change_refusal).unwrap();
    assert!(refusal.contains("(path withheld)"), "{refusal}");
    assert!(!refusal.contains("a.txt"), "{refusal}");
}
