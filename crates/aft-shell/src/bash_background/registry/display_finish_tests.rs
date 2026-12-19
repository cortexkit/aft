use super::*;
use crate::bash_background::{frames, persistence::work_counts, watchdog};
use crate::log_redact::SECRET_PLACEHOLDER;
use crossbeam_channel::{bounded, Receiver, Sender};

const SECRET: &str = "secret-configured-token-7283";
const LINE: &str = "capture\n";
const MIB: usize = 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(30);

type DisplayGate = (Sender<frames::BashBodies>, Receiver<()>);
static DISPLAY_GATES: Mutex<Option<HashMap<String, DisplayGate>>> = Mutex::new(None);

pub(in crate::bash_background::registry) fn observe_display(task: &str, body: &frames::BashBodies) {
    let gate = DISPLAY_GATES
        .lock()
        .unwrap()
        .as_mut()
        .and_then(|gates| gates.remove(task));
    if let Some((rendered, resume)) = gate {
        let _ = rendered.send(body.clone());
        let _ = resume.recv_timeout(DEADLINE);
    }
}

fn pause_display(task: &BgTask) -> (Receiver<frames::BashBodies>, Sender<()>) {
    let (rendered, bodies) = bounded(1);
    let (resume, wait) = bounded(1);
    DISPLAY_GATES
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(task.task_id.clone(), (rendered, wait));
    (bodies, resume)
}

fn ready_to_exit(
    registry: &BgTaskRegistry,
    dir: &tempfile::TempDir,
    stdout: &str,
    display: bool,
) -> Arc<BgTask> {
    let resolved = allocate_task_layout(dir.path(), "session").unwrap();
    let paths = resolved.paths.clone();
    let mut metadata = PersistedTask::starting(
        paths.task_id.clone(),
        "session".into(),
        "test command".into(),
        dir.path().into(),
        Some(dir.path().into()),
        None,
        true,
        false,
    );
    metadata.status = BgTaskStatus::Running;
    metadata.display = display.then(|| frames::TaskDisplay {
        identity: frames::Identity {
            runner: subc_protocol::Principal::Direct,
            call_key: "fixture".into(),
            schema_pin: "bash".into(),
        },
        capture_key: paths.task_id.clone(),
        reply_produced: true,
        deferred: true,
        held_ms: None,
        attempted: false,
    });
    write_task_at(&resolved, &metadata).unwrap();
    fs::write(&paths.stdout, stdout).unwrap();
    fs::write(&paths.stderr, b"").unwrap();
    fs::write(&paths.exit, b"0").unwrap();
    registry
        .insert_rehydrated_task(metadata, paths.clone(), true)
        .unwrap();
    let task = registry.task(&paths.task_id).unwrap();
    super::super::test_support::with_secret(&task, SECRET);
    task
}

fn pass(registry: &BgTaskRegistry, task: &BgTask) -> (usize, usize) {
    work_counts::reset();
    watchdog::run_pass(registry, WatchdogPassCause::Wake, &mut HashMap::new());
    assert!(task.is_terminal(), "watchdog did not observe the exit");
    let work = work_counts::get();
    (work.artifact_opens, work.artifact_bytes)
}

// These are the output fields used by the original bash reply, independently
// of the rich display. Keep the comparison on the same task so it also checks
// the saved artifact path and the preview's truncation trailer verbatim.
fn reply_output(registry: &BgTaskRegistry, task: &BgTask) -> Vec<u8> {
    let reply = registry
        .status(
            &task.task_id,
            &task.session_id,
            None,
            None,
            RUNNING_OUTPUT_PREVIEW_BYTES,
        )
        .unwrap();
    assert_eq!(reply.info.status, BgTaskStatus::Completed);
    assert_eq!(reply.exit_code, Some(0));
    assert!(reply.output_truncated);
    serde_json::to_vec(&(
        reply.output_preview,
        reply.output_truncated,
        reply.output_path,
        reply.bash_output_list_envelope,
    ))
    .unwrap()
}

fn fixture_output(mib: usize, with_end: bool) -> (String, usize, usize) {
    let start = LINE.repeat(frames::MAX_BASH_DETAIL_BYTES as usize / LINE.len() + 1);
    let mut stdout = start;
    let cut = stdout.len();
    // Put the exact secret in the omitted middle. A private-key marker there
    // makes the renderer withhold the suffix in case it starts inside the key.
    stdout.push_str(SECRET);
    stdout.push('\n');
    if !with_end {
        stdout.push_str("-----BEGIN PRIVATE KEY-----\n");
    }
    stdout.push_str(&LINE.repeat(mib * MIB / LINE.len()));
    stdout.push_str(&"x".repeat(96 * 1024));
    stdout.push('\n');
    let tail = stdout.len();
    stdout.push_str(&format!("ending {SECRET}\n"));
    (stdout, cut, tail)
}

fn assert_display(
    registry: &BgTaskRegistry,
    task: &Arc<BgTask>,
    actual: frames::BashBodies,
    stdout: &str,
    cut: usize,
    end: Option<usize>,
) {
    let (metadata, buffer) = {
        let state = task.lock_state().unwrap();
        (state.metadata.clone(), state.buffer.clone())
    };
    let inline = registry.display_bodies(task, &metadata, &buffer);
    let encode = |body: frames::BashBodies| {
        serde_json::to_vec(&(body.facts, body.detail, body.tail)).unwrap()
    };
    assert!(
        encode(actual.clone()) == encode(inline),
        "queued and inline display bodies differ"
    );

    let detail = actual.detail;
    assert!(
        detail["stdout"].as_str().unwrap() == &stdout[..cut],
        "display prefix differs from the original capture"
    );
    let omitted = &stdout[cut..end.unwrap_or(stdout.len())];
    assert_eq!(detail["omittedBytes"], omitted.len());
    assert_eq!(detail["omittedLines"], omitted.matches('\n').count());
    if end.is_some() {
        assert_eq!(
            detail["stdoutEnd"],
            format!("ending {SECRET_PLACEHOLDER}\n")
        );
    } else {
        assert!(detail.get("stdoutEnd").is_none());
        assert_eq!(detail["stdoutEndUnavailable"], "not_retained");
    }
    assert!(!detail.to_string().contains(SECRET));
}

#[test]
fn watchdog_queues_large_displays_without_scaling_its_reads_or_reordering_notices() {
    let fixture = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (smaller, small_cut, small_end) = fixture_output(5, true);
    let small = ready_to_exit(&registry, &fixture, &smaller, true);
    let (small_body, unpause_small) = pause_display(&small);
    let small_work = pass(&registry, &small);
    let rendered_small = small_body.recv_timeout(DEADLINE).unwrap();
    assert!(registry
        .pending_completions_for_session("session")
        .is_empty());

    // The only worker is still publishing the first display. An exit with
    // more output must be observed without waiting for it or reading more.
    let (larger, large_cut, _) = fixture_output(30, false);
    let large = ready_to_exit(&registry, &fixture, &larger, true);
    let (large_body, unpause_large) = pause_display(&large);
    let large_work = pass(&registry, &large);
    assert_eq!(
        small_work, large_work,
        "artifact opens and bytes on the watchdog thread"
    );
    assert!(large_body.try_recv().is_err());
    assert!(registry
        .pending_completions_for_session("session")
        .is_empty());

    // A task without display work can publish even while both display tasks
    // are waiting on the worker.
    let plain = ready_to_exit(&registry, &fixture, "done\n", false);
    pass(&registry, &plain);
    let completions = registry.pending_completions_for_session("session");
    assert_eq!(completions.len(), 1);
    assert_eq!(completions[0].task_id, plain.task_id);
    let small_reply = reply_output(&registry, &small);
    let large_reply = reply_output(&registry, &large);

    unpause_small.send(()).unwrap();
    let rendered_large = large_body.recv_timeout(DEADLINE).unwrap();
    let completions = registry.pending_completions_for_session("session");
    assert_eq!(completions.len(), 2);
    assert!(completions
        .iter()
        .any(|notice| notice.task_id == small.task_id));
    assert!(!completions
        .iter()
        .any(|notice| notice.task_id == large.task_id));
    unpause_large.send(()).unwrap();
    assert_display(
        &registry,
        &small,
        rendered_small,
        &smaller,
        small_cut,
        Some(small_end),
    );
    assert_display(&registry, &large, rendered_large, &larger, large_cut, None);

    let deadline = Instant::now() + DEADLINE;
    while registry.pending_completions_for_session("session").len() != 3 {
        assert!(
            Instant::now() < deadline,
            "the queued task lost its completion"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(reply_output(&registry, &small), small_reply);
    assert_eq!(reply_output(&registry, &large), large_reply);
}

#[test]
fn terminal_display_withholds_a_capped_capture_starting_inside_a_secret() {
    use crate::bash_background::persistence::replace_artifact_with_tail;
    let fixture = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    for (opening, retained) in [
        ("{\"password\": \"", "unlabeled-json-value\"}\n"),
        (
            "-----BEGIN PRIVATE KEY-----\n",
            "unlabeled-key-body\n-----END PRIVATE KEY-----\n",
        ),
    ] {
        let output = format!("{opening}{retained}");
        let task = ready_to_exit(&registry, &fixture, &output, false);
        registry.poll_task(&task).unwrap();
        let (metadata, buffer) = {
            let state = task.lock_state().unwrap();
            (state.metadata.clone(), state.buffer.clone())
        };
        let full = registry.display_bodies(&task, &metadata, &buffer);
        assert!(full.detail["stdout"]
            .as_str()
            .unwrap()
            .contains(SECRET_PLACEHOLDER));

        // A small cap exercises the same atomic replacement and cut record
        // a status reader can publish while the terminal display is queued.
        let removed =
            replace_artifact_with_tail(&task.paths, TaskArtifact::Stdout, retained.len() as u64)
                .unwrap();
        assert_eq!(removed, opening.len() as u64);
        assert_eq!(fs::read_to_string(&task.paths.stdout).unwrap(), retained);

        let capped = registry.display_bodies(&task, &metadata, &buffer);
        assert_eq!(
            capped.detail,
            serde_json::json!({"schema":"aft/bash-detail/1", "revision":1,
                "phase":"foreground_finished", "outputUnavailable":"not_retained"})
        );
    }
}
