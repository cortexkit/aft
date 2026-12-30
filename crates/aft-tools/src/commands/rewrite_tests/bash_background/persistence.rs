mod tests {
    #[test]
    fn source_guard_registered_artifact_consumers_do_not_reopen_paths_directly() {
        use std::collections::BTreeSet;
        use std::ffi::OsString;
        use std::{fs, path::Path};

        macro_rules! registry_sources {
            ($($name:literal),+ $(,)?) => {
                [$(($name, include_str!(concat!(
                    "../../../../../aft-shell/src/bash_background/registry/", $name
                )))),+]
            };
        }
        let registry_sources = registry_sources!(
            "agent_output.rs",
            "artifact_access.rs",
            "by_name_guard.rs",
            "cancelled_notices.rs",
            "census.rs",
            "child_exit.rs",
            "compact_tasks.rs",
            "completion.rs",
            "completion_listener.rs",
            "composition.rs",
            "database.rs",
            "display_finish.rs",
            "folder_wait.rs",
            "foreground_wait.rs",
            "garbage_collection.rs",
            "git_blob.rs",
            "journal_tasks.rs",
            "kill.rs",
            "kill_state.rs",
            "launch.rs",
            "launch_reply.rs",
            "live_delivery.rs",
            "live_process_count.rs",
            "mod.rs",
            "persisted_exit_recovery.rs",
            "pipe_tail.rs",
            "program_door_wait.rs",
            "program_starts.rs",
            "promotion.rs",
            "pty_capture.rs",
            "recovered_output.rs",
            "recovery.rs",
            "replay_memo.rs",
            "saved_delivery.rs",
            "saved_door_grants.rs",
            "saved_task_file.rs",
            "saved_task_scan.rs",
            "scope_control.rs",
            "session_cleanup.rs",
            "session_stop.rs",
            "status.rs",
            "structured_output.rs",
            "task_index.rs",
            "task_poll.rs",
            "task_records.rs",
            "task_row_mirror.rs",
            "terminal_output.rs",
            "terminal_preview.rs",
            "terminal_reply.rs",
            "terminal_watch_ack.rs",
            "wake_sessions.rs",
            "watch_delivery.rs",
        );
        let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo package directory");
        let registry_dir =
            Path::new(&manifest_dir).join("../aft-shell/src/bash_background/registry");
        let on_disk: BTreeSet<_> = fs::read_dir(&registry_dir)
            .unwrap_or_else(|error| {
                panic!(
                    "read registry directory {}: {error}",
                    registry_dir.display()
                )
            })
            .map(|entry| entry.expect("read registry directory entry"))
            .filter(|entry| entry.path().is_file())
            .map(|entry| entry.file_name())
            .filter(|name| {
                let name = name.to_string_lossy();
                name.ends_with(".rs") && !name.ends_with("_tests.rs")
            })
            .collect();
        let included: BTreeSet<_> = registry_sources
            .iter()
            .map(|&(name, _)| OsString::from(name))
            .collect();
        assert_eq!(
            on_disk,
            included,
            "Registry source inventory drifted: add missing files {:?} to the include_str! list; remove stale entries {:?}",
            on_disk.difference(&included).collect::<Vec<_>>(),
            included.difference(&on_disk).collect::<Vec<_>>(),
        );

        let rust_sources = [
            include_str!("../../../../../aft-shell/src/bash_background/buffer.rs"),
            include_str!("../../../../../aft-shell/src/bash_background/buffer_structured.rs"),
            include_str!("../../../../../aft-shell/src/bash_background/process.rs"),
            include_str!("../../../../../aft-shell/src/bash_background/pty_process.rs"),
            include_str!("../../../../../aft-base/src/task_watches.rs"),
            include_str!("../../../../../aft-shell/src/bash_background/watchdog.rs"),
            include_str!("../../bash_status.rs"),
        ];
        for source in rust_sources
            .into_iter()
            .chain(registry_sources.map(|(_, source)| source))
        {
            // A Windows checkout can have CRLF line endings. Without this the
            // split marker never matches there, so the guard would scan test
            // modules on Windows but not elsewhere. Scan the same production
            // text on every platform.
            let source = source.replace("\r\n", "\n");
            let production = source
                .split("#[cfg(test)]\nmod tests")
                .next()
                .unwrap_or(&source);
            for forbidden in [
                "File::open(&task.paths",
                "fs::read(&task.paths",
                "fs::read_to_string(&task.paths",
                "File::open(path)?",
            ] {
                assert!(
                    !production.contains(forbidden),
                    "registered artifact consumer contains raw path read: {forbidden}"
                );
            }
        }
        for source in [
            include_str!("../../../../../../packages/opencode-plugin/src/tools/bash.ts"),
            include_str!("../../../../../../packages/opencode-plugin/src/tools/bash_watch.ts"),
            include_str!("../../../../../../packages/pi-plugin/src/tools/bash.ts"),
        ] {
            for forbidden in [
                "fs.readFile(outputPath)",
                "fs.readFile(details.output_path)",
                "fs.open(outputPath",
            ] {
                assert!(
                    !source.contains(forbidden),
                    "plugin artifact consumer contains raw path read: {forbidden}"
                );
            }
        }
    }
}
