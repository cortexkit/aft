//! Files of a job that didn't end by itself: a local file is never replaced.

use super::*;
use crate::exec_remote::types::{
    BytePayload, Killed, ReturnChunk, ReturnManifest, ReturnManifestEntry,
};
use sha2::Digest;

const HALF: &[u8] = b"half a file";

/// Run a job to `record` that returns `src/a.rs`, which exists here, and
/// `test.log`, which doesn't. Returns the two local files and the report.
fn returned_by(record: TerminalRecord) -> (String, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().real_path().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/a.rs"), "mine").unwrap();
    let (registry, task_id, paths) =
        persist_accepted_with_snapshot(&root, root.join("unused"), "make");
    let task = registry.task(&task_id).unwrap();
    task.state
        .lock()
        .unwrap()
        .metadata
        .remote
        .as_mut()
        .unwrap()
        .return_paths = vec!["src/a.rs".into(), "test.log".into()];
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
        remote_report(&read_task(&paths.json).unwrap()).unwrap(),
    )
}

#[test]
fn runon_stopped_job_keeps_existing_files_and_returns_new_ones() {
    let ended = |outcome, killed| {
        let mut record = TerminalRecord::new(id(), outcome, 1, 0, 0);
        record.ran = Some(Ran::Remote);
        record.killed = killed;
        record
    };
    let half = std::str::from_utf8(HALF).unwrap();
    for record in [
        ended(Outcome::Exit { code: 143 }, Some(Killed::Cancel)),
        ended(Outcome::Exit { code: 137 }, Some(Killed::Deadline)),
        ended(Outcome::Signal { signal: 9 }, None),
        ended(Outcome::OutcomeUnknown, None),
        // An access violation, and a program that Windows stopped itself.
        ended(Outcome::WindowsExit { code: 0xc000_0005 }, None),
        ended(Outcome::WindowsExit { code: 0xc000_0409 }, None),
    ] {
        let label = format!("{record:?}");
        let (existing, new, report) = returned_by(record);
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
    ] {
        let label = format!("{outcome:?}");
        let (existing, new, report) = returned_by(ended(outcome, None));
        assert_eq!((existing.as_str(), new.as_str()), (half, half), "{label}");
        assert!(
            report.contains("src/a.rs: returned (11 bytes)"),
            "{label}: {report}"
        );
    }
}
