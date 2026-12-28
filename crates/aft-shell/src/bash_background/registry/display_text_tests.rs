use super::*;
use crate::log_redact::SecretValues;

fn secret_values(values: &[&str]) -> SecretValues {
    SecretValues::from_environment(
        values
            .iter()
            .map(|&value| (std::ffi::OsStr::new("API_TOKEN"), value.as_ref())),
    )
}

fn add_task(registry: &BgTaskRegistry, dir: &tempfile::TempDir, command: &str) -> Arc<BgTask> {
    let (_, task) = super::super::test_support::insert_terminal_piped_task(
        registry, dir, command, "", "", false,
    );
    task
}

fn describe(task: &BgTask, description: &str) {
    let mut state = task.lock_state().unwrap();
    state.metadata.shell_call = Some(crate::bash_background::shell_metadata::ShellCall {
        description: Some(description.into()),
        session: task.session_id.clone(),
        call_id: None,
        kind: "bash".into(),
    });
}

#[test]
fn display_cache_reuses_command_and_description() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let task = add_task(&registry, &dir, "API_TOKEN=example ./run");
    describe(&task, "Run the example");
    DISPLAY_REDACTIONS.with(|count| count.set(0));

    let first = registry.snapshot_with_terminal_cache(&task, 0);
    assert_eq!(
        first.display_command.as_deref(),
        Some("API_TOKEN=<REDACTED_SECRET> ./run"),
    );
    assert_eq!(first.description.as_deref(), Some("Run the example"));
    assert!(DISPLAY_REDACTIONS.with(|count| count.get()) > 0);
    DISPLAY_REDACTIONS.with(|count| count.set(0));

    let second = registry.snapshot_with_terminal_cache(&task, 0);
    assert_eq!(second.display_command, first.display_command);
    assert_eq!(second.description, first.description);
    assert_eq!(DISPLAY_REDACTIONS.with(|count| count.get()), 0);
}

#[test]
fn display_cache_remasks_an_older_task_when_its_values_change() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let task = add_task(&registry, &dir, "printf initialphrase laterphrase");
    describe(&task, "Checking laterphrase");
    *task.completion_secrets.lock().unwrap() = Some(secret_values(&["initialphrase"]));

    let first = registry.snapshot_with_terminal_cache(&task, 0);
    assert_eq!(
        first.display_command.as_deref(),
        Some("printf <REDACTED_SECRET> laterphrase"),
    );
    assert_eq!(first.description.as_deref(), Some("Checking laterphrase"));

    *task.completion_secrets.lock().unwrap() =
        Some(secret_values(&["initialphrase", "laterphrase"]));
    let second = registry.snapshot_with_terminal_cache(&task, 0);
    assert_eq!(
        second.display_command.as_deref(),
        Some("printf <REDACTED_SECRET> <REDACTED_SECRET>"),
    );
    assert_eq!(
        second.description.as_deref(),
        Some("Checking <REDACTED_SECRET>")
    );
}

#[test]
fn display_cache_preserves_redaction_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    for (command, expected) in [
        ("echo --token=example", "echo --token=<REDACTED_SECRET>"),
        (
            "curl -u admin:example https://example.com",
            "curl -u admin:<REDACTED_SECRET> https://example.com",
        ),
        ("printf 'a private phrase'", "printf '<REDACTED_SECRET>'"),
        ("printf '%s' ordinaryphrase", "printf '%s' ordinaryphrase"),
    ] {
        let task = add_task(&registry, &dir, command);
        describe(&task, command);
        *task.completion_secrets.lock().unwrap() = Some(secret_values(&["a private phrase"]));
        for _ in 0..2 {
            let snapshot = registry.snapshot_with_terminal_cache(&task, 0);
            assert_eq!(snapshot.display_command.as_deref(), Some(expected));
            assert_eq!(snapshot.description.as_deref(), Some(expected));
        }
    }
}

#[test]
fn display_cache_remasks_with_a_saved_ticket_digest() {
    const TICKET: &str = "d34db33f89ab01cd7654ef2098ac1357";
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let command = format!("printf {TICKET}");
    let task = add_task(&registry, &dir, &command);
    assert_eq!(
        registry
            .snapshot_with_terminal_cache(&task, 0)
            .display_command
            .as_deref(),
        Some(command.as_str())
    );
    task.lock_state().unwrap().metadata.completion_ticket_digest =
        Some(blake3::hash(TICKET.as_bytes()).to_hex().to_string());
    assert_eq!(
        registry
            .snapshot_with_terminal_cache(&task, 0)
            .display_command
            .as_deref(),
        Some("printf <REDACTED_SECRET>"),
    );
}

#[test]
fn display_cache_withholds_text_while_live_values_are_locked() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let task = add_task(&registry, &dir, "printf privatephrase");
    *task.completion_secrets.lock().unwrap() = Some(secret_values(&["privatephrase"]));
    assert_eq!(
        registry
            .snapshot_with_terminal_cache(&task, 0)
            .display_command
            .as_deref(),
        Some("printf <REDACTED_SECRET>")
    );
    let guard = task.completion_secrets.lock().unwrap();
    // Take only the display snapshot, not terminal output rendering, which also reads secrets.
    assert_eq!(task.snapshot(0).display_command, None);
    drop(guard);
    DISPLAY_REDACTIONS.with(|count| count.set(0));
    assert_eq!(
        task.snapshot(0).display_command.as_deref(),
        Some("printf <REDACTED_SECRET>")
    );
    assert_eq!(DISPLAY_REDACTIONS.with(|count| count.get()), 0);
}

#[test]
fn completion_snapshot_does_not_redact_a_title_for_foreground_or_awaited_work() {
    let dir = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let task = add_task(&registry, &dir, "TOKEN=example ./run");
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.notify_on_completion = false;
        state.metadata.completion_delivered = true;
    }
    DISPLAY_REDACTIONS.with(|count| count.set(0));
    let foreground = registry.completion_snapshot_for_task(&task).unwrap();
    assert!(foreground.display_command.is_none());
    assert_eq!(DISPLAY_REDACTIONS.with(|count| count.get()), 0);

    {
        let mut state = task.lock_state().unwrap();
        state.metadata.notify_on_completion = true;
        state.metadata.completion_delivered = false;
        state.metadata.awaited_work = Some(awaited_work::State::Open);
    }
    let awaited = registry.completion_snapshot_for_task(&task).unwrap();
    assert!(awaited.display_command.is_none());
    assert_eq!(DISPLAY_REDACTIONS.with(|count| count.get()), 0);
}

#[test]
#[ignore = "manual snapshot timing for a large retained registry"]
fn display_cache_snapshot_timing_20k() {
    let dir = tempfile::tempdir().unwrap();
    let seed_registry = BgTaskRegistry::default();
    let seed = add_task(&seed_registry, &dir, "true");
    describe(&seed, "Check privatephrase on the example server");
    let output = seed_registry.ensure_terminal_output_cache(&seed).unwrap();
    let template = seed.lock_state().unwrap().metadata.clone();
    let registry = BgTaskRegistry::default();
    let tasks = (0..20_000)
        .map(|index| {
            let mut metadata = template.clone();
            let id = format!("bash-{index:016x}");
            metadata.task_id = id.clone();
            metadata.command = format!(
                "API_TOKEN=example curl -u admin:example https://example.com/{index} privatephrase"
            );
            let paths =
                super::super::super::persistence::task_paths(dir.path(), &metadata.session_id, &id)
                    .unwrap();
            registry
                .insert_rehydrated_task(metadata, paths, true)
                .unwrap();
            let task = registry.task(&id).unwrap();
            // Preload empty terminal output so the timing does not include
            // opening output files or filling their separate cache.
            task.lock_state().unwrap().terminal_output_cache = Some(output.clone());
            *task.completion_secrets.lock().unwrap() = Some(secret_values(&["privatephrase"]));
            if (index + 1) % 5_000 == 0 {
                eprintln!("Registered {} of 20,000 tasks", index + 1);
            }
            task
        })
        .collect::<Vec<_>>();

    let snapshot_all = || {
        let started = Instant::now();
        for task in &tasks {
            std::hint::black_box(registry.snapshot_with_terminal_cache(task, 0));
        }
        started.elapsed()
    };
    let cold = snapshot_all();
    DISPLAY_REDACTIONS.with(|count| count.set(0));
    let mut warm = std::array::from_fn::<_, 5, _>(|_| snapshot_all());
    warm.sort_unstable();
    let redactions = DISPLAY_REDACTIONS.with(|count| count.get());
    eprintln!("20,000 retained tasks: cold={cold:?}, warm={warm:?}, warm redactions={redactions}");
}
