mod tests {
    use crate::bash_background::persistence::{task_paths, PersistedTask};
    use crate::bash_background::watches::{PatternMatch, WatchPattern};
    use crate::bash_background::BgTaskStatus;
    use crate::db::bash_watches::{self, BashPatternWatchRow};
    use aft_base::task_watch_lines::{format_watch_line_batch, LineBatch, RetryGap, WatchLine};
    use aft_engine::test_bridge::bash_remote::registry_support::registry_cases::*;
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    use std::time::Instant;

    fn save_existing_gap(
        storage: &std::path::Path,
        task: &str,
        watch: &str,
        version: u64,
        missing_offset: u64,
        retained_line: Option<(u64, &str)>,
    ) {
        let conn = crate::db::open(&storage.join("aft.db")).unwrap();
        let row = bash_watches::get_bash_pattern_watch(&conn, "opencode", "session", task, watch)
            .unwrap();
        let mut batch = LineBatch {
            version: Some(version),
            pending_id: Some(format!("{watch}:{version}")),
            snapshot: true,
            retry_gap: Some(RetryGap {
                reason: "retry_overflow".into(),
                dropped_notifications: 1,
                known_missing_occurrences: u64::from(retained_line.is_some()),
                first_offset: Some(missing_offset),
                last_offset: Some(missing_offset),
                evicted_through: version,
                eviction_epoch: "previous-connection".into(),
                last_match_version: missing_offset,
                ..RetryGap::default()
            }),
            ..LineBatch::default()
        };
        if let Some((offset, text)) = retained_line {
            batch.lines.push(WatchLine {
                stream: "output".into(),
                offset,
                end_offset: offset + 1,
                text: text.into(),
                count: 1,
                unavailable: false,
            });
        }
        let registered = row.is_some();
        let mut row = row.unwrap_or_else(|| BashPatternWatchRow {
            harness: "opencode".into(),
            session_id: "session".into(),
            task_id: task.into(),
            watch_id: watch.into(),
            pattern_kind: "substring".into(),
            pattern: String::new(),
            once: false,
            each_line: false,
            created_at: 0,
            stdout_offset: 0,
            stderr_offset: 0,
            pty_offset: 0,
            scanning: false,
            pending_match: false,
            match_text: None,
            match_offset: None,
            match_context: None,
            match_batch: None,
        });
        row.pending_match = true;
        row.match_text = Some("watch delivery gap".into());
        row.match_offset = Some(version as i64);
        row.match_context = Some(format_watch_line_batch(task, &batch));
        row.match_batch = Some(serde_json::to_string(&batch).unwrap());
        if registered {
            bash_watches::upsert_bash_pattern_watch(&conn, &row).unwrap();
        } else {
            bash_watches::upsert_delivery_gap(&conn, &row).unwrap();
        }
    }

    #[test]
    fn recovered_terminal_reply_matches_live_status_text() {
        crate::subc::lower_hooks::register();
        use crate::commands::bash_orchestrate::{decide_bash_step, BashStep};
        for (status, exit, reason, expected) in [
            (BgTaskStatus::Failed, None, Some("spawn aborted"), "failed"),
            (BgTaskStatus::Failed, Some(17), None, "[exit code: 17]"),
            (BgTaskStatus::Killed, None, None, "killed"),
            (
                BgTaskStatus::Killed,
                None,
                Some("cancelled by caller"),
                "killed",
            ),
            (
                BgTaskStatus::TimedOut,
                None,
                Some("timeout elapsed"),
                "[command timed out]",
            ),
            (BgTaskStatus::Failed, Some(0x8000_0000), None, "2147483648"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let task_id = random_slug();
            let paths = task_paths(dir.path(), "session", &task_id).unwrap();
            let mut metadata = PersistedTask::starting(
                task_id,
                "session".into(),
                "unused".into(),
                dir.path().to_path_buf(),
                Some(dir.path().to_path_buf()),
                None,
                false,
                false,
            );
            metadata.mark_terminal(status.clone(), exit, reason.map(str::to_string));
            let row = metadata.to_bash_task_row("runner", &paths).unwrap();
            let snapshot = terminal_db_row_snapshot(row, metadata);
            let now = Instant::now();
            let BashStep::Done(live) =
                decide_bash_step(snapshot.clone(), now, true, false, now, "terminal")
            else {
                panic!("terminal record must have a live foreground result");
            };
            let context = crate::subc_format::FormatContext::from_tool_call(
                "bash",
                &serde_json::json!({}),
                dir.path(),
            );
            let live_text =
                crate::subc_format::format_response_with_context("bash", &live, &context);
            let key = crate::db::call_ledger::Key {
                carrier: "reserved:carrier".into(),
                call_key: "terminal".into(),
            };
            let (frame, _, retained_body) =
                aft_engine::test_bridge::bash_remote::recovered_bash_frame(
                    snapshot,
                    &key,
                    dir.path(),
                    None,
                )
                .expect("terminal recovered frame");
            let retained = retained_body
                .as_deref()
                .expect("recovered native result is retained");
            assert!(retained.len() < crate::db::call_ledger::MAX_TOOL_RESULT_SOURCE_BYTES);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(retained).unwrap()["version"],
                1
            );
            let body: serde_json::Value = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(body["content"][0]["text"], live_text);
            assert!(
                live.success,
                "a failed command is still a successful tool call"
            );
            assert_eq!(body["isError"], false);
            assert!(
                live_text.contains(expected),
                "terminal {status:?}/{exit:?}/{reason:?} lost its status: {body}"
            );
            if let Some(reason) = reason {
                assert!(live_text.contains(reason), "{live_text}");
            }
        }
    }

    #[test]
    fn saved_gap_survives_restart_and_requires_exact_ack() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, _, _) = each_line_running_fixture(dir.path());
        let _reap = KillTasksOnDrop::new(registry.clone());
        let watch = registry
            .register_watch(
                task.task_id().to_owned(),
                WatchPattern::Substring("READY".into()),
                false,
            )
            .unwrap();
        let mut first = PatternMatch {
            durable_pending: false,
            task_id: task.task_id().to_owned(),
            watch_id: watch.clone(),
            match_text: "READY first".into(),
            match_offset: 10,
            context: "READY first".into(),
            once: false,
            batch: None,
            literal_pattern: false,
        };
        persist_watch_match(&registry, "session", task.task_id(), &mut first, 20, 0, 0);
        let mut second = first.clone();
        second.match_offset = 30;
        second.match_text = "READY second".into();
        persist_watch_match(&registry, "session", task.task_id(), &mut second, 40, 0, 0);
        save_existing_gap(
            dir.path(),
            task.task_id(),
            &watch,
            31,
            10,
            Some((30, "READY second")),
        );
        let pending = registry
            .pending_pattern_matches_for_session("session")
            .into_iter()
            .find(|f| f.watch_id == watch)
            .unwrap();
        let gap = pending.batch.as_ref().unwrap().retry_gap.as_ref().unwrap();
        assert_eq!(gap.reason, "retry_overflow");
        assert_eq!(gap.dropped_notifications, 1);
        assert_eq!(gap.known_missing_occurrences, 1);
        assert_eq!(gap.first_offset, Some(10));
        assert!(pending.context.contains("they cannot be recovered."));
        for terminal in [false, true] {
            ack_persisted_watches_for_task(&registry, "session", task.task_id(), terminal);
            assert!(registry
                .pending_pattern_matches_for_session("session")
                .iter()
                .any(|frame| frame.watch_id == watch));
        }
        assert!(registry
            .ack_pattern_match_for_session("session", task.task_id(), &watch, 30)
            .unwrap()
            .is_none());
        let (restarted, _, _) = registry_with_db_and_frames(dir.path());
        let restored = restarted
            .pending_pattern_matches_for_session("session")
            .into_iter()
            .find(|f| f.watch_id == watch)
            .unwrap();
        assert_eq!(restored.match_offset, pending.match_offset);
        assert_eq!(
            restored
                .batch
                .unwrap()
                .retry_gap
                .unwrap()
                .dropped_notifications,
            1
        );
        restarted
            .ack_pattern_match_for_session("session", task.task_id(), &watch, pending.match_offset)
            .unwrap()
            .unwrap();
        assert!(!restarted
            .pending_pattern_matches_for_session("session")
            .iter()
            .any(|f| f.watch_id == watch));
        save_existing_gap(dir.path(), task.task_id(), &watch, 41, 20, None);
        let newer = restarted
            .pending_pattern_matches_for_session("session")
            .into_iter()
            .find(|f| f.watch_id == watch)
            .unwrap();
        assert!(newer.match_offset > pending.match_offset);
        assert!(restarted
            .ack_pattern_match_for_session("session", task.task_id(), &watch, pending.match_offset)
            .unwrap()
            .is_none());
        restarted
            .ack_pattern_match_for_session("session", task.task_id(), &watch, newer.match_offset)
            .unwrap()
            .unwrap();
    }

    #[test]
    fn saved_gap_without_matches_does_not_consume_once_watch() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, _, watch) = each_line_running_fixture_with_once(dir.path(), true);
        let _reap = KillTasksOnDrop::new(registry.clone());
        save_existing_gap(dir.path(), task.task_id(), &watch, 11, 10, None);
        let pending = registry
            .pending_pattern_matches_for_session("session")
            .pop()
            .unwrap();
        assert!(!pending.once);
        assert!(!pending.batch.as_ref().unwrap().has_matches());
        assert_eq!(
            pending
                .batch
                .as_ref()
                .unwrap()
                .retry_gap
                .as_ref()
                .unwrap()
                .known_missing_occurrences,
            0
        );
        registry
            .ack_pattern_match_for_session("session", task.task_id(), &watch, pending.match_offset)
            .unwrap()
            .unwrap();
        assert_eq!(registry.active_watch_count(task.task_id()), 1);
        append_each_line_output(&task.paths().stdout, b"READY after gap\n");
        registry.scan_task_watch_output(&task);
        let matched = registry
            .pending_pattern_matches_for_session("session")
            .pop()
            .unwrap();
        assert!(matched.once);
        assert!(matched.batch.as_ref().unwrap().retry_gap.is_none());
    }

    #[test]
    fn acknowledged_saved_gap_for_retired_watch_does_not_replay_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, _, _) = each_line_running_fixture(dir.path());
        let _reap = KillTasksOnDrop::new(registry.clone());
        save_existing_gap(dir.path(), task.task_id(), "retired-watch", 11, 10, None);
        let notice = registry
            .pending_pattern_matches_for_session("session")
            .into_iter()
            .find(|f| f.watch_id == "retired-watch")
            .unwrap();
        assert!(!notice.once);
        assert!(notice.batch.as_ref().unwrap().lines.is_empty());
        registry
            .ack_pattern_match_for_session(
                "session",
                task.task_id(),
                "retired-watch",
                notice.match_offset,
            )
            .unwrap()
            .unwrap();
        let (restarted, _, _) = registry_with_db_and_frames(dir.path());
        assert!(!restarted
            .pending_pattern_matches_for_session("session")
            .iter()
            .any(|f| f.watch_id == "retired-watch"));
    }

    #[test]
    fn saved_gap_for_missing_task_stays_pending_until_exact_ack() {
        let dir = tempfile::tempdir().unwrap();
        let (_registry, _, _) = registry_with_db_and_frames(dir.path());
        save_existing_gap(dir.path(), "missing-task", "missing-watch", 11, 10, None);
        let (restarted, _, _) = registry_with_db_and_frames(dir.path());
        let notice = restarted
            .pending_pattern_matches_for_session("session")
            .pop()
            .unwrap();
        assert_eq!(notice.task_id, "missing-task");
        assert!(!notice.once);
        assert_eq!(notice.watch_id, "missing-watch");
        assert!(restarted
            .ack_pattern_match_for_session(
                "session",
                "missing-task",
                "missing-watch",
                notice.match_offset - 1
            )
            .unwrap()
            .is_none());
        restarted
            .ack_pattern_match_for_session(
                "session",
                "missing-task",
                "missing-watch",
                notice.match_offset,
            )
            .unwrap()
            .unwrap();
        assert!(restarted
            .pending_pattern_matches_for_session("session")
            .is_empty());
    }
}
