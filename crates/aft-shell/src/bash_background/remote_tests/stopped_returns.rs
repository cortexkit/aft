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
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "mine").unwrap();
    let (registry, task_id, paths) =
        persist_accepted_with_snapshot(&root, root.join("unused"), "make");
    let task = registry.task(&task_id).unwrap();
    {
        let mut state = task.state.lock().unwrap();
        let remote = state.metadata.remote.as_mut().unwrap();
        remote.return_paths = vec!["src/a.rs".into(), "test.log".into()];
        // Nobody changes the local file while the job runs.
        remote.capture_notes = runon_capture::capture_notes(&root, &remote.return_paths);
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
    let verdict = exec::grade(&record);
    sink.terminal(&record, &verdict).unwrap();
    let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
    (
        read("src/a.rs"),
        read("test.log"),
        read_task(&paths.json).unwrap(),
    )
}

fn ended(outcome: Outcome, killed: Option<Killed>) -> TerminalRecord {
    let mut record = TerminalRecord::new(id(), outcome, 1, 0, 0);
    record.ran = Some(Ran::Remote);
    record.killed = killed;
    record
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
