use super::*;

#[test]
fn runon_capture_renders_the_old_warning_from_a_record_without_command_names() {
    let dir = tempfile::tempdir().unwrap();
    let (_registry, _task, paths) = persist_accepted_with_snapshot(
        dir.path(),
        dir.path().join("unused-connection"),
        "printf capture",
    );
    let mut old: serde_json::Value =
        serde_json::from_slice(&fs::read(&paths.json).unwrap()).unwrap();
    let remote = old["remote"].as_object_mut().unwrap();
    assert!(!remote.contains_key("copy_warning_commands"));
    assert_eq!(remote.insert("copy_warning".into(), true.into()), None);
    let metadata: PersistedTask = serde_json::from_value(old).unwrap();
    let note = completion_preview::rendered_execution_note(&metadata).unwrap();
    assert_eq!(note.lines().last(), Some("Copied while another command in this checkout was still running; its changes may be missing from the job."));
}

#[test]
fn runon_capture_keeps_its_warning_on_success_without_a_memory_cap_line() {
    let dir = tempfile::tempdir().unwrap();
    let (_registry, _task, paths) = persist_accepted_with_snapshot(
        dir.path(),
        dir.path().join("unused-connection"),
        "printf capture",
    );
    let mut metadata = read_task(&paths.json).unwrap();
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    metadata.execution_note = None;
    metadata.memory_policy = Some(crate::bash_background::memory_limit::MemoryPolicy {
        mib: 64,
        kind: "test enforcement".into(),
        cgroup: None,
    });
    metadata.remote.as_mut().unwrap().capture_notes.active = true;
    assert_eq!(
        completion_preview::rendered_execution_note(&metadata).as_deref(),
        Some("Copied while another command in this checkout was still running; its changes may be missing from the job.")
    );
}
