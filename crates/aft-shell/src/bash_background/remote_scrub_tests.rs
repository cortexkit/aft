use super::fixture::persist_accepted_with_snapshot;
use super::*;
use crate::exec_remote::wire_fixture::id;

#[test]
fn local_secret_scrub_remote_path_masks_split_records_and_preserves_off_and_empty_modes() {
    for (enabled, registered) in [(false, false), (true, false), (true, true)] {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, _) =
            persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "printf remote");
        registry.set_local_secret_scrubbing(enabled);
        let task = registry.task(&task_id).unwrap();
        let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
        let password = b"later-remote-password";
        let id = "0123456789abcdef0123456789abcdef";
        let scope = serde_json::from_value(serde_json::json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "ref":"remote-head", "scope_epoch":1, "kind":"head", "owner_authorized":true
        }))
        .unwrap();
        if registered {
            registry
                .register_local_secret_mask(&task.session_id, &scope, id, password)
                .unwrap();
        }
        for (index, stream) in [OutputStream::Stdout, OutputStream::Stderr]
            .into_iter()
            .enumerate()
        {
            sink.output(index as u64 * 2 + 1, stream.clone(), &password[..5])
                .unwrap();
            sink.output(index as u64 * 2 + 2, stream, &password[5..])
                .unwrap();
        }
        sink.unknown_output(5, &password[..5]).unwrap();
        sink.unknown_output(6, &password[5..]).unwrap();
        sink.finish_masks().unwrap();
        sink.commit(|_| {}).unwrap();
        let expected = if registered {
            secret_rules::scrub::placeholder_for(&format!("local-{id}"))
        } else {
            password.to_vec()
        };
        for file in [
            &mut sink.stdout,
            &mut sink.stderr,
            sink.unknown.as_mut().unwrap(),
        ] {
            use std::io::Read;
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut bytes = vec![];
            file.read_to_end(&mut bytes).unwrap();
            assert_eq!(
                bytes, expected,
                "enabled={enabled}, registered={registered}"
            );
        }
        let state = task.state.lock().unwrap();
        let remote = state.metadata.remote.as_ref().unwrap();
        assert_eq!(remote.stdout_len, expected.len() as u64);
        assert_eq!(remote.stderr_len, expected.len() as u64);
        assert_eq!(remote.unknown_len, expected.len() as u64);
    }
}

#[test]
fn local_secret_scrub_remote_interruption_withholds_masked_output_but_preserves_exit_status() {
    for registered in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, _) =
            persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "printf remote");
        registry.set_local_secret_scrubbing(true);
        let task = registry.task(&task_id).unwrap();
        let scope = serde_json::from_value(serde_json::json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "ref":"interrupted-head", "scope_epoch":1, "kind":"head", "owner_authorized":true
        }))
        .unwrap();
        if registered {
            registry
                .register_local_secret_mask(
                    &task.session_id,
                    &scope,
                    "0123456789abcdef0123456789abcdef",
                    b"transport-password",
                )
                .unwrap();
        }
        let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
        sink.output(1, OutputStream::Stdout, b"transport-").unwrap();
        sink.suppress_interrupted_masks();
        sink.output(2, OutputStream::Stdout, b"password").unwrap();
        let record =
            TerminalRecord::new(id(), Outcome::Exit { code: 7 }, 3, 0, 0).with_ran(Ran::Remote);
        let verdict = exec::grade(&record);
        sink.terminal(&record, &verdict).unwrap();
        registry.remote_terminal(&task, verdict, None);
        let result = registry
            .status(
                &task_id,
                &task.session_id,
                Some(dir.path()),
                Some(dir.path()),
                8192,
            )
            .unwrap();
        assert_eq!(result.exit_code, Some(7));
        let bytes = fs::read(&task.paths.stdout).unwrap();
        if registered {
            assert!(bytes.is_empty());
            assert!(task.state.lock().unwrap().metadata.output_withheld);
            assert!(result
                .output_preview
                .contains(crate::local_secret::refusal::OUTPUT_WITHHELD_NOTICE));
        } else {
            assert_eq!(bytes, b"transport-password");
            assert!(!task.state.lock().unwrap().metadata.output_withheld);
            assert!(!result
                .output_preview
                .contains(crate::local_secret::refusal::OUTPUT_WITHHELD_NOTICE));
        }
    }
}
