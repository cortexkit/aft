//! Files of a job that didn't end by itself: a local file is never replaced.

use super::*;
use crate::bash_background::registry::return_files::release_0_75;
use crate::exec_remote::types::{
    BytePayload, Killed, ReturnChunk, ReturnManifest, ReturnManifestEntry,
};
use sha2::Digest;

const HALF: &[u8] = b"half a file";

/// Run a job to `record` that returns `src/a.rs`, which exists here, and
/// `test.log`, which doesn't. Returns the two local files and the saved task.
fn returned_by(record: TerminalRecord) -> (String, String, PersistedTask) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    let saved = deliver_returns(&root, record, || {});
    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
    (read("src/a.rs"), read("test.log"), saved)
}

fn deliver_returns(
    root: &Path,
    record: TerminalRecord,
    before_delivery: impl FnOnce(),
) -> PersistedTask {
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "mine").unwrap();
    let (registry, task_id, paths) =
        persist_accepted_with_snapshot(root, root.join("unused"), "make");
    let task = registry.task(&task_id).unwrap();
    {
        let mut state = task.state.lock().unwrap();
        let remote = state.metadata.remote.as_mut().unwrap();
        remote.return_paths = vec!["src/a.rs".into(), "test.log".into()];
        remote.capture_notes = runon_capture::capture_notes(root, &remote.return_paths);
    }
    let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
    let entries = ["src/a.rs", "test.log"].map(|path| {
        let mut entry = ReturnManifestEntry::returned(
            path,
            HALF.len() as u64,
            format!("{:x}", sha2::Sha256::digest(HALF)),
        );
        entry.chunks = Some(1);
        entry
    });
    for index in 0..2u32 {
        sink.return_chunk(&ReturnChunk::new(
            id(),
            u64::from(index),
            index,
            0,
            BytePayload(HALF.to_vec()),
        ))
        .unwrap();
    }
    sink.return_manifest(
        &ReturnManifest::new(
            id(),
            2,
            entries.to_vec(),
            2 * HALF.len() as u64,
            exec::return_max_bytes(),
        ),
        None,
    )
    .unwrap();
    assert_eq!(fs::read(root.join("src/a.rs")).unwrap(), b"mine");
    before_delivery();
    let verdict = exec::grade(&record);
    sink.terminal(&record, &verdict).unwrap();
    read_task(&paths.json).unwrap()
}

fn ended(outcome: Outcome, killed: Option<Killed>) -> TerminalRecord {
    let mut record = TerminalRecord::new(id(), outcome, 1, 0, 0);
    record.ran = Some(Ran::Remote);
    record.killed = killed;
    record
}

#[test]
fn runon_disk_full_returns_keep_existing_and_warn_for_new_files() {
    for (code, detail) in [
        (0, "rule=disk_full; output_incomplete=true; extra"),
        (0, "rule=disk_full; extra"),
        (7, "rule=disk_full; extra"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().real_path().unwrap();
        let record = ended(Outcome::Exit { code }, None).with_refusal_detail(detail);
        assert!(matches!(exec::grade(&record), Verdict::Exited { .. }));
        let saved = deliver_returns(&root, record, || {});
        assert_eq!(fs::read(root.join("src/a.rs")).unwrap(), b"mine");
        assert_eq!(
            fs::read(root.join("src/a.rs.returned-00000001")).unwrap(),
            HALF
        );
        assert_eq!(fs::read(root.join("test.log")).unwrap(), HALF);
        let report = remote_report(&saved).unwrap();
        assert!(report.contains(
            "src/a.rs: kept your file, because the build server's disk was full and this one may be incomplete. The returned copy is src/a.rs.returned-00000001\n  test.log: returned (11 bytes), but the build server's disk was full, so it may be incomplete"
        ), "{report}");
    }
}

#[test]
fn runon_disk_full_returns_use_requested_path_if_local_file_was_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    let record = ended(Outcome::Exit { code: 0 }, None).with_refusal_detail("rule=disk_full;");
    let saved = deliver_returns(&root, record, || {
        fs::remove_file(root.join("src/a.rs")).unwrap()
    });
    assert_eq!(fs::read(root.join("src/a.rs")).unwrap(), HALF);
    assert!(!root.join("src/a.rs.returned-00000001").exists());
    assert!(remote_report(&saved).unwrap().contains(
        "src/a.rs: returned (11 bytes), but the build server's disk was full, so it may be incomplete"
    ));
}

#[test]
fn runon_disk_full_returns_do_not_replace_an_earlier_copy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    let first = root.join("src/a.rs.returned-00000001");
    let record = ended(Outcome::Exit { code: 0 }, None).with_refusal_detail("rule=disk_full;");
    let saved = deliver_returns(&root, record, || fs::write(&first, "first copy").unwrap());
    assert_eq!(fs::read(root.join("src/a.rs")).unwrap(), b"mine");
    assert_eq!(fs::read(&first).unwrap(), b"first copy");
    assert_eq!(
        fs::read(root.join("src/a.rs.returned-00000001-2")).unwrap(),
        HALF
    );
    assert!(remote_report(&saved)
        .unwrap()
        .contains("The returned copy is src/a.rs.returned-00000001-2"));
}

#[tokio::test]
async fn runon_disk_full_returns_use_the_saved_terminal_after_restart() {
    let daemon = return_daemon("three-chunks-short-last").await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    fs::create_dir(root.join("dist")).unwrap();
    fs::write(root.join("dist/app.bin"), "good local file").unwrap();
    let (original, task_id, paths) =
        persist_accepted_with_snapshot(&root, daemon.connection.clone(), "make dist");
    let task = original.task(&task_id).unwrap();
    let point = {
        let mut state = task.state.lock().unwrap();
        let remote = state.metadata.remote.as_mut().unwrap();
        remote.explicit_runon = true;
        remote.return_paths = vec!["dist/app.bin".into()];
        remote.capture_notes = runon_capture::capture_notes(&root, &remote.return_paths);
        remote.point().unwrap()
    };
    let mut sink = TaskSink::new(&original, task.clone()).unwrap();
    let mut consumer = exec::StreamConsumer::resume(point);
    // The vector starts at the first return chunk, after the job's output.
    consumer
        .consume(
            StreamRecord::Output(Output::new(
                0,
                OutputStream::Stdout,
                BytePayload(Vec::new()),
            )),
            &mut sink,
        )
        .unwrap();
    let detail = "rule=disk_full; output_incomplete=true; extra";
    // The full-disk terminal arrived, but a missing chunk stopped settlement.
    // The daemon's replay sends the normal terminal from the vector; only the
    // saved terminal proves that the disk was full.
    for record in
        crate::exec_remote::return_vectors::return_vector_records("three-chunks-short-last")
    {
        match record {
            StreamRecord::Accepted(_) => {}
            StreamRecord::ReturnChunk(chunk) if chunk.seq == 3 => {}
            StreamRecord::Terminal(record) => assert!(matches!(
                consumer.consume(
                    StreamRecord::Terminal(record.with_refusal_detail(detail)),
                    &mut sink
                ),
                Err(exec::Error::RecoveryRequired { .. })
            )),
            record => consumer.consume(record, &mut sink).unwrap(),
        }
    }
    let saved = read_task(&paths.json).unwrap().remote.unwrap();
    assert!(saved.returned_files.is_none());
    assert_eq!(saved.return_first_seq, Some(1));
    let gap = saved.gap_recovery.unwrap();
    assert_eq!(gap.from_seq, 3);
    assert_eq!(gap.terminal.refusal_detail(), Some(detail));
    std::mem::forget(sink.returns.take());
    drop(sink);
    drop(task);
    original.inner.shutdown.store(true, Ordering::SeqCst);
    drop(original);

    let restarted = registry();
    restarted.replay_session(&root, "session").unwrap();
    let done = terminal(&restarted, &task_id).await;
    assert_eq!(done.exit_code, Some(0), "{}", done.output_preview);
    assert!(done.output_preview.contains(
        "dist/app.bin: kept your file, because the build server's disk was full and this one may be incomplete. The returned copy is dist/app.bin.returned-00000001"
    ), "{}", done.output_preview);
    assert_eq!(
        fs::read(root.join("dist/app.bin")).unwrap(),
        b"good local file"
    );
    assert_eq!(
        fs::read(root.join("dist/app.bin.returned-00000001")).unwrap(),
        b"0123456789"
    );
}

#[test]
fn runon_disk_full_returns_still_skip_existing_files_if_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    let record = ended(Outcome::Exit { code: 137 }, Some(Killed::Deadline))
        .with_refusal_detail("rule=disk_full;");
    let saved = deliver_returns(&root, record, || {});
    assert_eq!(fs::read(root.join("src/a.rs")).unwrap(), b"mine");
    assert!(!root.join("src/a.rs.returned-00000001").exists());
    let report = remote_report(&saved).unwrap();
    assert!(report.contains(
        "src/a.rs: not returned (the command was stopped before it finished, so the local file was kept)\n  test.log: returned (11 bytes), but the build server's disk was full, so it may be incomplete"
    ), "{report}");
}

#[test]
fn runon_stopped_job_keeps_existing_files_and_returns_new_ones() {
    let half = std::str::from_utf8(HALF).unwrap();
    for record in [
        ended(Outcome::Exit { code: 143 }, Some(Killed::Cancel)),
        ended(Outcome::Exit { code: 137 }, Some(Killed::Deadline)),
        ended(Outcome::Signal { signal: 9 }, None),
        ended(Outcome::OutcomeUnknown, None),
        // An access violation, and a program that Windows stopped itself.
        ended(Outcome::WindowsExit { code: 0xc000_0005 }, None),
        ended(Outcome::WindowsExit { code: 0xc000_0409 }, None),
        // Unhandled exceptions in .NET and in C++.
        ended(Outcome::WindowsExit { code: 0xe043_4352 }, None),
        ended(Outcome::WindowsExit { code: 0xe06d_7363 }, None),
        // The shell that ran the command reports a program ended by SIGSEGV or
        // SIGABRT, on Linux and in Git Bash.
        ended(Outcome::Exit { code: 139 }, None),
        ended(Outcome::Exit { code: 134 }, None),
        ended(Outcome::WindowsExit { code: 139 }, None),
        // `crashing-program | tee log`: only the part of the pipeline tells.
        ended(Outcome::Exit { code: 0 }, None).with_pipestatus(vec![139, 0]),
    ] {
        let label = format!("{record:?}");
        let (existing, new, saved) = returned_by(record);
        let report = remote_report(&saved).unwrap();
        assert_eq!(existing, "mine", "{label}");
        assert_eq!(new, half, "{label}");
        assert!(
            report.contains(
                "src/a.rs: not returned (the command was stopped before it finished, so the local file was kept)\n  test.log: returned (11 bytes)"
            ),
            "{label}: {report}"
        );
    }
    // A command that ended by itself, also with an error, wrote its file.
    for outcome in [
        Outcome::Exit { code: 0 },
        Outcome::Exit { code: 1 },
        Outcome::WindowsExit { code: 1 },
        // `exit(-1)` in a program.
        Outcome::WindowsExit { code: u32::MAX },
        // A script that stopped its own server and waited for it.
        Outcome::Exit { code: 143 },
    ] {
        let label = format!("{outcome:?}");
        let (existing, new, saved) = returned_by(ended(outcome, None));
        let report = remote_report(&saved).unwrap();
        assert_eq!((existing.as_str(), new.as_str()), (half, half), "{label}");
        assert!(
            report.contains("src/a.rs: returned (11 bytes)"),
            "{label}: {report}"
        );
    }
}

/// Somebody can go back to 0.75.0 before a stopped job's result was read.
#[test]
fn runon_stopped_job_report_is_readable_by_0_75_0() {
    let (.., saved) = returned_by(ended(Outcome::Exit { code: 143 }, Some(Killed::Cancel)));
    let report = release_0_75::read(&saved.remote.unwrap().returned_files.unwrap());
    let outcomes: Vec<_> = report
        .into_iter()
        .map(|entry| (entry.path, entry.outcome))
        .collect();
    assert_eq!(
        outcomes,
        [
            (
                "src/a.rs".to_string(),
                release_0_75::ReturnOutcome::NotReturned {
                    reason: release_0_75::NotReturned::LocalWrite {
                        error:
                            "the command was stopped before it finished, so the local file was kept"
                                .into(),
                    },
                }
            ),
            (
                "test.log".to_string(),
                release_0_75::ReturnOutcome::Returned {
                    bytes: 11,
                    replaced: None,
                }
            ),
        ]
    );
}
