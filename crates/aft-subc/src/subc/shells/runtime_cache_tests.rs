use super::*;
use crate::bash_background::persistence::read_task_at;
use aft_engine::test_bridge::bash_remote::with_artifact_opens;

#[test]
fn shells_v1_cached_collection_matches_fresh_rows_and_watch_frames() {
    use std::io::Write;
    let (dir, ctx, executor, app) = status_context();
    let db = app.db().unwrap();
    let mut tasks = Vec::new();
    for index in 0..4 {
        let (_, _, task) = captured(dir.path(), b"before\n", index == 1, true);
        let metadata = read_task_at(&task).unwrap();
        crate::db::bash_tasks::upsert_bash_task(
            &db.lock().unwrap(),
            &metadata.to_bash_task_row("test", &task.paths).unwrap(),
        )
        .unwrap();
        if index < 2 {
            ctx.bash_background()
                .insert_shell_fixture(metadata, task.paths.clone())
                .unwrap();
        }
        tasks.push(task);
    }
    let primed = collect_at_revision(&executor, Some(&db), true, DbFacts::default(), 0);
    let mut cached = collect_at_revision(&executor, Some(&db), true, primed.db, 0).db;
    let mut legacy = DbFacts::default();
    let mut old_state = state::State::new("same-epoch".into());
    let mut new_state = state::State::new("same-epoch".into());
    let filter = Filter {
        agent_ids: None,
        include_workers: Some(true),
        cursor: None,
    };
    for step in 0..9 {
        match step {
            1 => {} // A watchdog wake with no task changes must do no opens.
            2 => {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&tasks[0].paths.stderr)
                    .unwrap()
                    .write_all(b"stderr\n")
                    .unwrap();
            }
            3 => {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&tasks[1].paths.pty)
                    .unwrap()
                    .write_all(b"pty\n")
                    .unwrap();
            }
            4 => {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&tasks[2].paths.stdout)
                    .unwrap()
                    .write_all(b"stored\n")
                    .unwrap();
            }
            5 => {
                ctx.bash_background()
                    .update_shell_fixture(&tasks[0].paths.task_id, |metadata| {
                        metadata.status = BgTaskStatus::Running;
                        metadata.finished_at = None;
                        metadata.exit_code = None;
                        metadata.status_reason = None;
                        metadata.duration_ms = None;
                    })
                    .unwrap();
            }
            6 => {
                ctx.bash_background()
                    .update_shell_fixture(&tasks[0].paths.task_id, |metadata| {
                        metadata.mark_terminal(BgTaskStatus::Completed, Some(7), None);
                    })
                    .unwrap();
            }
            7 => {
                std::fs::remove_file(&tasks[3].paths.stdout).unwrap();
            }
            8 => {
                std::fs::write(&tasks[3].paths.stdout, b"replaced\n").unwrap();
            }
            _ => {}
        }
        with_artifact_opens(|count| count.set(0));
        let actual = collect_at_revision(&executor, Some(&db), true, cached, step);
        let opens = with_artifact_opens(|count| count.get());
        if step == 5 || step == 6 {
            let live = actual
                .rows
                .iter()
                .find(|row| row.task_id == tasks[0].paths.task_id)
                .unwrap();
            assert_eq!(live.state, if step == 5 { "running" } else { "ended" });
            assert_eq!(
                live.exit.as_ref().and_then(|exit| exit.code),
                if step == 5 { None } else { Some(7) }
            );
            assert_eq!(live.ended_at_ms.is_some(), step == 6);
        }
        if step == 1 {
            assert_eq!(opens, 0, "unchanged retained tasks were reopened");
        }
        if step == 2 || step == 3 {
            assert_eq!(
                opens,
                if step == 3 { 1 } else { 2 },
                "an unrelated task was sampled"
            );
        }
        let fresh = super::legacy::collect_legacy(&executor, Some(&db), true, legacy, step);
        let mut actual_rows = actual.rows.clone();
        let mut fresh_rows = fresh.rows.clone();
        actual_rows.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        fresh_rows.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        assert_eq!(
            serde_json::to_vec(&actual_rows).unwrap(),
            serde_json::to_vec(&fresh_rows).unwrap(),
            "rows at step {step}"
        );
        let old_sequence = old_state.sequence;
        let new_sequence = new_state.sequence;
        old_state.replace(fresh.rows, fresh.status);
        new_state.replace(actual.rows, actual.status);
        assert_eq!(
            serde_json::to_vec(&old_state.replay(&filter, true, old_sequence)).unwrap(),
            serde_json::to_vec(&new_state.replay(&filter, true, new_sequence)).unwrap(),
            "watch frames at step {step}"
        );
        cached = actual.db;
        legacy = fresh.db;
    }
}

#[test]
fn shells_v1_saved_rows_follow_committed_store_changes_not_watch_revisions() {
    let (dir, _ctx, executor, app) = status_context();
    let db = app.db().unwrap();
    let first = collect_at_store_revision(&executor, Some(&db), true, DbFacts::default(), 10, 1);
    db.lock()
        .unwrap()
        .trace_v2(
            rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT,
            Some(trace_facts_sql),
        )
        .unwrap();
    FACTS_SQL_TRACE.with(|trace| trace.borrow_mut().clear());
    let unchanged = collect_at_store_revision(&executor, Some(&db), true, first.db, 11, 1);
    assert!(
        FACTS_SQL_TRACE.with(|trace| trace
            .borrow()
            .iter()
            .all(|sql| !sql.contains("FROM bash_tasks"))),
        "a watch revision reloaded saved task rows"
    );
    // A second connection deliberately bypasses the Rust writer API, just as
    // another daemon process would. Only SQLite's data_version can detect it.
    let other = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let (_, _, task) = captured(dir.path(), b"restored\n", false, true);
    let metadata = read_task_at(&task).unwrap();
    let row = metadata.to_bash_task_row("test", &task.paths).unwrap();
    let tx = other.unchecked_transaction().unwrap();
    tx.execute("INSERT INTO bash_tasks(harness,session_id,task_id,project_key,command,cwd,status,started_at,completed_at,stdout_path,stderr_path,metadata) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)", rusqlite::params![row.harness,row.session_id,row.task_id,row.project_key,row.command,row.cwd,row.status,row.started_at,row.completed_at,row.stdout_path,row.stderr_path,row.metadata]).unwrap();
    let before_commit = collect_at_store_revision(&executor, Some(&db), false, unchanged.db, 11, 1);
    assert!(before_commit.rows.is_empty());
    tx.commit().unwrap();
    let committed = collect_at_store_revision(&executor, Some(&db), false, before_commit.db, 11, 1);
    assert!(committed.rows_refreshed);
    assert_eq!(committed.rows.len(), 1);
    db.lock()
        .unwrap()
        .trace_v2(
            rusqlite::trace::TraceEventCodes::empty(),
            None::<fn(rusqlite::trace::TraceEvent<'_>)>,
        )
        .unwrap();
}

#[test]
fn shells_v1_local_store_writer_generations_cover_insert_update_delete_and_rollback() {
    use crate::db::bash_tasks::*;
    let dir = tempfile::tempdir().unwrap();
    let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
    let (_, _, task) = captured(dir.path(), b"done\n", false, true);
    let mut row = read_task_at(&task)
        .unwrap()
        .to_bash_task_row("test", &task.paths)
        .unwrap();
    row.completion_delivered = true;
    row.metadata = r#"{"completion_delivered":false}"#.into();
    let changed = |write: &dyn Fn()| {
        let before = store_revision();
        write();
        assert!(store_revision() > before);
    };
    changed(&|| insert_bash_task_if_missing(&conn, &row).unwrap());
    changed(&|| upsert_bash_task(&conn, &row).unwrap());
    changed(&|| {
        checkpoint_bash_task_acknowledgement(&conn, "test", &row.session_id, &row.task_id).unwrap()
    });
    changed(&|| {
        assert_eq!(
            delete_delivered_terminal_bash_task(
                &conn,
                "test",
                &row.session_id,
                &row.task_id,
                "test"
            )
            .unwrap(),
            1
        );
    });
    upsert_bash_task(&conn, &row).unwrap();
    changed(&|| {
        assert_eq!(
            delete_bash_task(&conn, "test", &row.session_id, &row.task_id).unwrap(),
            1
        );
    });
    let tx = conn.unchecked_transaction().unwrap();
    changed(&|| upsert_bash_task(&tx, &row).unwrap());
    tx.rollback().unwrap();
    assert!(get_bash_task(&conn, "test", &row.session_id, &row.task_id)
        .unwrap()
        .is_none());
    row.completed_at = Some(1);
    std::fs::remove_dir_all(&task.paths.dir).unwrap();
    upsert_bash_task(&conn, &row).unwrap();
    changed(&|| {
        assert_eq!(
            crate::bash_background::persistence::retention::prune_terminal_rows(
                &conn,
                i64::MAX / 2,
                5
            )
            .unwrap()
            .removed,
            1
        );
    });
}

#[test]
fn shells_v1_source_guard_task_store_writers_are_generation_tracked() {
    /// Whether `code` contains `call`, wherever its lines are broken.
    fn calls(code: &str, call: &str) -> bool {
        code.split_whitespace().collect::<String>().contains(call)
    }
    fn sources(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy();
            if path.is_dir() {
                if name != "tests" {
                    sources(&path, files);
                }
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && !name.ends_with("_tests.rs")
                && name != "tests.rs"
            {
                files.push(path);
            }
        }
    }
    fn visit(
        node: tree_sitter::Node<'_>,
        source: &str,
        path: &std::path::Path,
        writer: &regex::Regex,
        count: &mut usize,
    ) {
        let mut cursor = node.walk();
        let mut test_only = false;
        for child in node.named_children(&mut cursor) {
            let text = &source[child.byte_range()];
            if child.kind() == "attribute_item" {
                test_only |= text.contains("cfg(")
                    && text
                        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
                        .any(|word| word == "test")
                    && !text.contains("test-hooks");
                test_only |= text.contains("::test") || text == "#[test]";
                continue;
            }
            if !test_only {
                if matches!(child.kind(), "string_literal" | "raw_string_literal")
                    && writer.is_match(text)
                {
                    let mut parent = child.parent();
                    let mut tracked = false;
                    while let Some(ancestor) = parent {
                        let code = &source[ancestor.byte_range()];
                        if ancestor.kind() == "call_expression" {
                            if let Some(function) = ancestor.child_by_field_name("function") {
                                // The narrow updates share one helper, which counts
                                // the write itself.
                                tracked |= match source[function.byte_range()].rsplit("::").next() {
                                    Some("record_store_write" | "record_task_write") => true,
                                    Some("execute_narrow_update") => source
                                        .split("fn execute_narrow_update(")
                                        .nth(1)
                                        .and_then(|helper| helper.split("\n}").next())
                                        .is_some_and(|helper| {
                                            calls(helper, "record_task_write(conn.execute(")
                                                && helper.matches(".execute(").count() == 1
                                        }),
                                    _ => false,
                                };
                            }
                        }
                        if ancestor.kind() == "function_item" {
                            // Prepared retention deletes execute the statement
                            // later, once per candidate, rather than at prepare.
                            tracked |= code.contains("fn delete_prepared_terminal_rows(")
                                && calls(code, "record_task_write(delete.execute(");
                            break;
                        }
                        parent = ancestor.parent();
                    }
                    assert!(
                        tracked,
                        "untracked bash_tasks writer at {}:{}: {text}",
                        path.display(),
                        child.start_position().row + 1
                    );
                    *count += 1;
                } else {
                    visit(child, source, path, writer, count);
                }
            }
            test_only = false;
        }
    }
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_rust::LANGUAGE.into())
        .unwrap();
    let writer = regex::Regex::new(r"(?i)\b(?:INSERT\s+(?:OR\s+\w+\s+)?INTO|REPLACE\s+INTO|UPDATE|DELETE\s+FROM)\s+bash_tasks\b").unwrap();
    let mut files = Vec::new();
    for root in [
        "src",
        "../aft/src",
        "../aft-tools/src",
        "../aft-engine/src",
        "../aft-shell/src",
        "../aft-base/src",
        "../aft-db/src",
    ] {
        sources(&crate::test_support::manifest_dir().join(root), &mut files);
    }
    let mut count = 0;
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        if !writer.is_match(&source) {
            continue;
        }
        let tree = parser.parse(&source, None).unwrap();
        visit(tree.root_node(), &source, &file, &writer, &mut count);
    }
    assert!(
        count >= 9,
        "writer inventory did not visit known production SQL sites: {count}"
    );
}

/// Collects with the given facts and reports the artifact opens, persistence
/// file and directory opens, and wall time that one collection cost.
fn measured(
    executor: &Executor,
    db: &crate::db::DbMutex,
    facts: DbFacts,
) -> (Collected, u64, usize, Duration) {
    use aft_engine::test_bridge::bash_remote::work_counts;
    with_artifact_opens(|count| count.set(0));
    work_counts::reset();
    let started = Instant::now();
    let collected = collect_at_revision(executor, Some(db), true, facts, 0);
    let elapsed = started.elapsed();
    (
        collected,
        with_artifact_opens(|count| count.get()),
        work_counts::get().opens,
        elapsed,
    )
}

pub(super) fn append(path: &std::path::Path, bytes: &[u8]) {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

/// Registries keep finished tasks for a day, while the feed shows only the
/// last sixty minutes of them. Neither the expired tasks nor unchanged
/// retained ones may cost a file open per collection, and new output must
/// reopen only the task that wrote it.
#[test]
fn shells_v1_idle_collection_opens_nothing_and_new_output_reopens_one_task() {
    use aft_engine::test_bridge::bash_remote::work_counts;
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    let (dir, ctx, executor, app) = status_context();
    let db = app.db().unwrap();
    let registry = ctx.bash_background();
    let mut retained = Vec::new();
    for index in 0..400 {
        let (_, _, task) = captured(dir.path(), b"output\n", false, true);
        let mut metadata = read_task_at(&task).unwrap();
        if index % 2 == 1 {
            metadata.finished_at = Some(now() - RETENTION_MS - 60_000);
        } else {
            retained.push(task.paths.clone());
        }
        registry
            .insert_shell_fixture(metadata, task.paths.clone())
            .unwrap();
    }
    // Without a watchdog no task gets an in-memory output revision, so every
    // retained task here is checked through its own file stamps.
    assert!(!registry.watchdog_started_for_test());
    let primed = collect_at_store_revision(&executor, Some(&db), true, DbFacts::default(), 0, 0);
    assert_eq!(primed.rows.len(), 200);
    work_counts::reset();
    let tick = collect_at_store_revision(&executor, Some(&db), false, primed.db, 0, 0);
    let counts = work_counts::get();
    println!(
        "ordinary idle timer collection: {} persistence opens, {} stats",
        counts.opens, counts.stats
    );
    assert!(!tick.rows_refreshed);
    assert_eq!((counts.opens, counts.stats), (0, 0));

    with_artifact_opens(|count| count.set(0));
    work_counts::reset();
    let probe = collect_with_revisions(
        &executor,
        Some(&db),
        SampleRows::ProbeLiveOutput,
        tick.db,
        0,
        0,
    );
    let counts = work_counts::get();
    let artifact_opens = with_artifact_opens(|count| count.get());
    println!(
        "throttled idle probe collection: {artifact_opens} artifact opens, {} persistence opens, {} stats",
        counts.opens, counts.stats
    );
    assert!(!probe.rows_refreshed, "an unchanged probe rebuilt the rows");
    assert_eq!((artifact_opens, counts.opens, counts.stats), (0, 0, 400));

    let (idle, artifact_opens, file_opens, elapsed) = measured(&executor, &db, probe.db);
    let stats = work_counts::get().stats;
    println!(
        "explicit idle row collection, 200 retained + 200 expired live tasks: {:.3} ms, {artifact_opens} artifact opens, {file_opens} persistence opens, {stats} stats",
        elapsed.as_secs_f64() * 1e3
    );
    assert_eq!(stats, 400, "only the retained tasks should be stamped");
    assert_eq!(
        (artifact_opens, file_opens),
        (0, 0),
        "an idle collection opened task files"
    );
    let mut before = idle.rows.clone();
    before.sort_by(|a, b| a.task_id.cmp(&b.task_id));

    let changed = &retained[7];
    append(&changed.stdout, b"more output\n");
    let (after, artifact_opens, _, _) = measured(&executor, &db, idle.db);
    assert_eq!(artifact_opens, 2, "a task without new output was sampled");
    let mut after = after.rows;
    after.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    assert_eq!(after.len(), before.len());
    for (old, new) in before.iter().zip(&after) {
        if new.task_id == changed.task_id {
            assert_eq!(new.output_bytes.stdout, old.output_bytes.stdout + 12);
        } else {
            assert_eq!(
                serde_json::to_value(old).unwrap(),
                serde_json::to_value(new).unwrap()
            );
        }
    }
}

/// The watchdog stamps the output of the tasks it polls. A collection reuses
/// such a task's snapshot until the watchdog reports new output, without
/// checking the task's files itself.
#[test]
fn shells_v1_watched_task_is_resampled_only_after_the_watchdog_sees_output() {
    use aft_engine::test_bridge::bash_remote::{BgTaskRegistryTestExt as _, BgTaskTestExt as _};
    let (dir, ctx, executor, app) = status_context();
    let db = app.db().unwrap();
    let registry = ctx.bash_background();
    let (_, _, task) = captured(dir.path(), b"first\n", false, false);
    let mut metadata = read_task_at(&task).unwrap();
    // Remote fixtures stay running without claiming a local child PID.
    metadata.remote = Some(serde_json::from_value(json!({"harness":"test","session":"plain-session","job_id":"0b816da2-78cb-4fef-8abc-000000000001","stdout_len":6,"stderr_len":0,"cancel_requested":false})).unwrap());
    crate::bash_background::persistence::write_task_at(&task, &metadata).unwrap();
    registry
        .insert_shell_fixture(metadata, task.paths.clone())
        .unwrap();
    // No watchdog thread may race the passes this test runs by hand.
    assert!(!registry.watchdog_started_for_test());
    // The watchdog's samples count only while an app watches the list.
    let viewers = Arc::<ShellViewers>::default();
    registry.share_shell_viewers(&viewers);
    let _viewer = viewers.watch();
    let live = registry.task_for_test(&task.paths.task_id).unwrap();
    assert!(registry
        .running_tasks()
        .iter()
        .any(|task| Arc::ptr_eq(task, &live)));
    registry.note_shell_output(&live);
    let noted = live.shell_output_revision().unwrap();
    let primed = collect_at_revision(&executor, Some(&db), true, DbFacts::default(), 0);
    assert_eq!(primed.rows[0].output_bytes.stdout, 6);
    registry.note_shell_output(&live);
    assert_eq!(
        live.shell_output_revision(),
        Some(noted),
        "a pass without new output advanced the revision"
    );

    append(&task.paths.stdout, b"second\n");
    let (stale, artifact_opens, file_opens, _) = measured(&executor, &db, primed.db);
    assert_eq!((artifact_opens, file_opens), (0, 0));
    assert_eq!(stale.rows[0].output_bytes.stdout, 6);

    registry.note_shell_output(&live);
    assert_eq!(live.shell_output_revision(), Some(noted + 1));
    let (fresh, artifact_opens, _, _) = measured(&executor, &db, stale.db);
    assert_eq!(artifact_opens, 2);
    assert_eq!(fresh.rows[0].output_bytes.stdout, 13);
}

/// `facts.saved` is reloaded only when the store changes. A DB-only task that
/// was in the window when its row was loaded and expires afterwards must drop
/// out without its files being opened on every later collection.
#[test]
fn shells_v1_saved_row_expiring_after_priming_opens_nothing() {
    use aft_engine::test_bridge::bash_remote::work_counts;
    let (dir, _ctx, executor, app) = status_context();
    let db = app.db().unwrap();
    let (_, _, task) = captured(dir.path(), b"output\n", false, true);
    let metadata = read_task_at(&task).unwrap();
    crate::db::bash_tasks::upsert_bash_task(
        &db.lock().unwrap(),
        &metadata.to_bash_task_row("test", &task.paths).unwrap(),
    )
    .unwrap();
    let primed = collect_at_revision(&executor, Some(&db), true, DbFacts::default(), 0);
    assert_eq!(primed.rows.len(), 1);
    // Age the row past the window without the store reporting a change, as
    // the passing of time does: the loaded copy, and the stored row through
    // this same connection, whose writes neither `data_version` nor the task
    // store's write generation sees. Another test's write can still bump that
    // process-wide generation and force a reload; the stored row is aged too,
    // so a reload finds nothing to show either.
    let expired = (now() - RETENTION_MS - 60_000) as i64;
    // The task's own file ages with it, so only the guard before sampling can
    // keep this collection from opening the task's files.
    let mut aged = metadata.clone();
    aged.finished_at = Some(expired as u64);
    crate::bash_background::persistence::write_task_at(&task, &aged).unwrap();
    db.lock()
        .unwrap()
        .execute(
            "UPDATE bash_tasks SET completed_at = ?1 WHERE task_id = ?2",
            rusqlite::params![expired, metadata.task_id],
        )
        .unwrap();
    let mut facts = primed.db;
    assert_eq!(facts.saved.len(), 1);
    facts.saved.values_mut().next().unwrap().completed_at = Some(expired);
    for _ in 0..2 {
        with_artifact_opens(|count| count.set(0));
        work_counts::reset();
        let collected = collect_at_revision(&executor, Some(&db), true, facts, 0);
        assert!(collected.rows.is_empty(), "an expired saved row was shown");
        assert_eq!(
            (
                with_artifact_opens(|count| count.get()),
                work_counts::get().opens
            ),
            (0, 0),
            "an expired saved row was sampled"
        );
        facts = collected.db;
    }
}
