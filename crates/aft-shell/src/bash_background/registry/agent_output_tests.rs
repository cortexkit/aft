use super::super::test_support::insert_terminal_piped_task;
use super::*;
use crate::bash_background::persistence::create_task_layout;
use crate::log_redact::SECRET_PLACEHOLDER;
use std::sync::atomic::AtomicUsize;

const KEY: &str = "ghp_XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX";
const SESSION: &str = "session";

#[test]
fn agent_output_terminal_cache_reuses_only_clean_summaries_and_never_changes_artifacts() {
    let registry = BgTaskRegistry::default();
    let root = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    registry.set_compressor_with_exit_code({
        let calls = calls.clone();
        move |_, text, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            CompressionResult::new(text)
        }
    });
    let readable =
        "pass=22895 fail=0 PW='12345678' ssh://git@host/repo https://docs.rs\",\"author\":\"x@y";
    let input = format!(
        "{} {KEY}\r\n{readable}\r\n",
        ".".repeat(COMPRESS_INPUT_HEAD_BYTES - 15)
    );
    let (id, task) = insert_terminal_piped_task(&registry, &root, "cmd", &input, "", true);
    let status = |id| registry.status(id, SESSION, None, None, 8192).unwrap();
    let first = status(&id);
    assert!(first.output_preview.contains(readable));
    assert!(!first.output_preview.contains("XXXXXXXX"));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(first.output_preview, status(&id).output_preview);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(fs::read_to_string(&task.paths.stdout).unwrap(), input);
    let (clean, _) = insert_terminal_piped_task(&registry, &root, "cmd", readable, "", true);
    assert_eq!(status(&clean).output_preview, readable);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn agent_output_structured_result_masks_before_its_cut() {
    let registry = BgTaskRegistry::default();
    let root = tempfile::tempdir().unwrap();
    let half = 512 * 1024;
    let middle = 128 * 1024;
    let mut input = ".".repeat(2 * half + middle);
    // Both cuts bisect a credential. Only the head contains its first byte.
    let protected = format!(" {KEY} ");
    for boundary in [half, half + middle] {
        let start = boundary - 15;
        input.replace_range(start..start + protected.len(), &protected);
    }
    let end = "\nlast row\n";
    input.replace_range(input.len() - end.len().., end);
    let (id, task) = insert_terminal_piped_task(&registry, &root, "cmd", &input, "", false);
    let result = registry.structured_output(&id, SESSION).unwrap();
    assert!(result.truncated);
    assert!(result.output.contains("last row"));
    assert!(result.output.contains("[... 131072 bytes omitted ...]"));
    assert_eq!(result.output.matches(SECRET_PLACEHOLDER).count(), 1);
    assert!(!result.output.contains("ghp_"));
    assert!(!result.output.contains("XXXXXXXX"));
    assert_eq!(
        result.full_output_path.as_deref(),
        task.paths.stdout.to_str()
    );
    assert_eq!(fs::read_to_string(&task.paths.stdout).unwrap(), input);
}

#[test]
fn agent_output_drops_a_capture_fragment_but_keeps_later_lines() {
    let registry = BgTaskRegistry::default();
    let root = tempfile::tempdir().unwrap();
    let input = format!("before {KEY}\n{KEY}\nready\n");
    let id = random_slug();
    let layout = create_task_layout(root.path(), SESSION, &id).unwrap();
    let mut metadata = PersistedTask::starting(
        id.clone(),
        SESSION.into(),
        "cmd".into(),
        root.path().into(),
        Some(root.path().into()),
        None,
        false,
        false,
    );
    metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    write_task_at(&layout, &metadata).unwrap();
    fs::write(&layout.paths.stdout, &input).unwrap();
    fs::write(&layout.paths.stderr, "").unwrap();
    let retained = KEY.len() * 2 + "\n\nready\n".len() - 13;
    super::super::super::persistence::replace_artifact_with_tail(
        &layout.paths,
        TaskArtifact::Stdout,
        retained as u64,
    )
    .unwrap();
    registry
        .insert_rehydrated_task(metadata, layout.paths.clone(), true)
        .unwrap();
    let snapshot = registry.status(&id, SESSION, None, None, 8192).unwrap();
    assert!(snapshot.output_truncated);
    assert!(snapshot.output_preview.contains("ready"));
    assert!(snapshot.output_preview.contains(SECRET_PLACEHOLDER));
    assert!(!snapshot.output_preview.contains("XXXXXXXX"));
    assert!(
        snapshot.output_preview.contains("not shown")
            || snapshot.output_preview.contains("truncated")
    );
    assert!(fs::read_to_string(&layout.paths.stdout)
        .unwrap()
        .contains(KEY));
}

#[test]
fn agent_output_restart_rebuilds_inherited_values() {
    const ENV: &str = "EXAMPLE_REBUILT_API_TOKEN";
    const VALUE: &str = "synthetic opaque environment value";
    if std::env::var(ENV).as_deref() != Ok(VALUE) {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "agent_output_restart_rebuilds_inherited_values",
                "--nocapture",
            ])
            .env(ENV, VALUE)
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (id, task) = insert_terminal_piped_task(&registry, &root, "cmd", VALUE, "", false);
    drop(registry);
    let registry = BgTaskRegistry::default();
    let (reply, _) = registry
        .terminal_status_from_disk(&id, SESSION, None, root.path())
        .unwrap();
    assert_eq!(reply.output_preview, SECRET_PLACEHOLDER);
    assert_eq!(fs::read_to_string(&task.paths.stdout).unwrap(), VALUE);
}
