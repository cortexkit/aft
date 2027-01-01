use super::*;
use crate::subc::rich_ui::notices::pull;
use aft_engine::test_bridge::display_data::late_result_bus::views::{
    confirm_notice_views, fail_notice_views,
};
use cortexkit_role_tool_display::{NoticeBody, NoticeWrite};
use futures_util::FutureExt;
use serde_json::json;
use subc_protocol::Principal;

use super::super::{
    announce_retained, due_read, read_for_reader, read_published, stage_records, tests::test_writer,
};

pub(super) struct TestNoticeWriter {
    pub(super) writer: Writer,
    pub(super) views: NoticeViewsReady,
    pub(super) queued: tokio::sync::Notify,
}

tokio::task_local! {
    pub(super) static NOTICE_WRITER: std::sync::Arc<TestNoticeWriter>;
}

#[tokio::test]
async fn display_burst_keeps_500_records_and_announces_the_notice_before_its_hint() {
    use crate::subc::runner_notices::{send_hint_for_test, test_endpoint};
    use aft_engine::test_bridge::display_data::late_result_bus::display::{
        publish_one, ReadyPublisher,
    };

    struct Bus {
        entered: tokio::sync::Notify,
        publish: tokio::sync::Notify,
        ready: parking_lot::Mutex<Vec<String>>,
    }
    impl ReadyPublisher for Bus {
        async fn ready(&self, id: &str, _body: Vec<u8>) -> Result<(), &'static str> {
            if crate::subc::rich_ui::notices::is_notice_id(id) {
                self.entered.notify_one();
                self.publish.notified().await;
            } else {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            self.ready.lock().push(id.to_owned());
            Ok(())
        }
    }

    let hooks = crate::late_result_bus::Hooks {
        take_due_read: || NOTICE_WRITER.with(|test| due_read(&mut test.writer.outbox.lock())),
        mark_read_published: |id, ok| {
            NOTICE_WRITER.with(|test| {
                read_published(&mut test.writer.outbox.lock(), id, ok);
            })
        },
        announce: |id, bytes, publish| {
            Box::pin(async move {
                let test = NOTICE_WRITER.with(std::sync::Arc::clone);
                announce_retained(&test.writer, id, bytes, publish).await
            })
        },
        publish_awaited: |_| Box::pin(async { Ok(None) }),
        bus_snapshot: || &[],
        observe_catalog: |_| None,
    };
    let dir = tempfile::tempdir().unwrap();
    let writer = std::sync::Arc::new(TestNoticeWriter {
        writer: test_writer(dir.path().join("aft.db")),
        views: NoticeViewsReady::default(),
        queued: Default::default(),
    });
    let expected = {
        use crate::subc::rich_ui::outbox::{ceilings, Identity};
        let mut outbox = writer.writer.outbox.lock();
        outbox.staging = Some(Default::default());
        let now = Instant::now();
        (0..500)
            .map(|n| {
                assert!(outbox.admit(
                    Identity {
                        runner: Principal::Reserved {
                            module_id: "runner".into()
                        },
                        call_key: format!("burst:{n}"),
                        schema_pin: "pin:1".into(),
                    },
                    cortexkit_role_tool_display::DisplayKind::Detail,
                    json!({"index": n}),
                    &ceilings(),
                    now,
                ));
                // The independent push path is keeping up, but the bus is not.
                outbox.pop_due(now).unwrap().record_id
            })
            .collect::<Vec<_>>()
    };
    confirm_notice_views(&writer.views);
    let bus = Bus {
        entered: Default::default(),
        publish: Default::default(),
        ready: Default::default(),
    };
    let session = "notice-card-order";
    let runner = test_endpoint::capture(session, false);
    let text = "Use search for the next lookup. Here is why.";
    let publish = async {
        writer.queued.notified().await;
        publish_one(&bus, Some(&hooks)).await;
    };
    let acknowledge = async {
        bus.entered.notified().await;
        assert!(
            runner.receiver.try_recv().is_err(),
            "runner received the hint before bus publication"
        );
        bus.publish.notify_one();
    };
    tokio::time::timeout(
        Duration::from_secs(20),
        NOTICE_WRITER.scope(writer.clone(), async {
            tokio::select! {
                _ = stage_records(&writer.writer) => unreachable!(),
                _ = async {
                    tokio::join!(send_hint_for_test(session, text), publish, acknowledge);
                    for id in &expected {
                        while !publish_one(&bus, Some(&hooks)).await {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        assert_eq!(bus.ready.lock().last(), Some(id));
                        assert!(writer.writer.store.read(id.clone(), crate::db::display_records::now_ms()).await.is_ok());
                    }
                } => {}
            }
        }),
    )
    .await
    .unwrap();
    let send = runner
        .receiver
        .try_recv()
        .expect("runner received the hint");
    assert_eq!(send.request["params"]["prompt"], text);
    let ids = bus.ready.lock().clone();
    assert_eq!(&ids[1..], expected);
    let bytes = writer
        .writer
        .store
        .read(ids[0].clone(), crate::db::display_records::now_ms())
        .await
        .unwrap();
    let notice: NoticeWrite = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        notice.send_id,
        send.request["params"]["send_id"].as_str().unwrap()
    );
    assert_eq!(
        notice.body.data["summary"],
        "Use search for the next lookup."
    );
    assert_eq!(notice.body.data["text"], text);
}

fn queue_for_wait(writer: &Writer, id: &str) {
    writer
        .outbox
        .lock()
        .reads
        .insert(id.into(), vec![], 0, Instant::now());
}

#[tokio::test(start_paused = true)]
async fn notice_announcement_wait_bypasses_a_down_bus() {
    let dir = tempfile::tempdir().unwrap();
    let writer = test_writer(dir.path().join("aft.db"));
    let id = "notice:down";
    queue_for_wait(&writer, id);
    assert!(
        wait_for_announcement(&writer, id, || false, std::future::pending)
            .now_or_never()
            .is_some()
    );
    assert!(writer.outbox.lock().reads.notice_pending(id));
}

#[tokio::test(start_paused = true)]
async fn notice_announcement_wait_shares_one_second_across_a_stalled_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let writer = test_writer(dir.path().join("aft.db"));
    let started = tokio::time::Instant::now();
    queue_for_wait(&writer, "notice:first");
    let first = wait_for_announcement(&writer, "notice:first", || true, std::future::pending);
    let mut first = std::pin::pin!(first);
    assert!(futures_util::poll!(&mut first).is_pending());
    tokio::time::advance(Duration::from_millis(999)).await;
    assert!(futures_util::poll!(&mut first).is_pending());
    tokio::time::advance(Duration::from_millis(1)).await;
    first.await;
    for i in 0..30 {
        let id = format!("notice:late-{i}");
        queue_for_wait(&writer, &id);
        wait_for_announcement(&writer, &id, || true, std::future::pending).await;
    }
    assert_eq!(started.elapsed(), Duration::from_secs(1));
}

// These tests cover publication after storage succeeds, not the caller's
// preparation budget. Wait for each SQLite operation, including a cold open.
async fn stage_for_display(writer: &Writer, PullRecord { id, bytes }: PullRecord) {
    assert!(writer
        .store
        .prepare_awaited_notice(id.clone(), bytes)
        .await
        .expect("prepare awaited notice"));
    assert!(writer
        .store
        .commit_awaited_notice(id.clone())
        .await
        .expect("commit awaited notice"));
    writer
        .store
        .activate_awaited_notice(id)
        .await
        .expect("activate awaited notice");
}

#[tokio::test]
async fn tool_provider_awaited_finish_announces_its_record_once_across_restart() {
    use crate::bash_background::{
        persistence::PersistedTask, BgTaskRegistry, BgTaskStatus, TaskIdentity,
    };
    use crate::protocol::{BashCompletedFrame, PushFrame};
    use crate::subc::rich_ui::notices::for_awaited_work;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    let key = "bash-0000000000000001";
    let mut task = PersistedTask::starting(
        key.into(),
        "worker".into(),
        "printf hello".into(),
        dir.path().into(),
        None,
        None,
        true,
        false,
    );
    task.launching_identity = Some(TaskIdentity {
        principal: Some("reserved:broca".into()),
        harness: "runner".into(),
        session: "worker".into(),
    });
    task.mark_terminal(BgTaskStatus::Completed, Some(0), None);
    let frame = PushFrame::BashCompleted(BashCompletedFrame::new(
        key,
        "worker",
        BgTaskStatus::Completed,
        Some(0),
        "printf hello",
        "hello",
        false,
        None,
        None,
        false,
    ));
    let registry = BgTaskRegistry::new(Default::default());
    let record = || for_awaited_work(&registry, &frame, &task, task.started_at).unwrap();
    let id = record().id;
    stage_for_display(&writer, record()).await;
    let bytes = writer
        .store
        .read(id.clone(), crate::db::display_records::now_ms())
        .await
        .unwrap();
    let notice: NoticeWrite = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(notice.send_id, id);
    assert_eq!(notice.session, "worker");
    assert_eq!(notice.kind, "notice");
    assert_eq!(notice.body.view, "bash_finished:1");
    // The pending announcement survives losing AFT's in-memory queues.
    drop(writer);
    let writer = test_writer(path.clone());
    assert_eq!(
        writer.store.restore_pending_notice_count().await.unwrap(),
        1
    );
    let first = publish_pending_with(&writer, |published| {
        assert_eq!(published, id);
        std::future::ready(Ok(()))
    })
    .await
    .unwrap();
    assert_eq!(first.as_deref(), Some(id.as_str()));

    // Rebuilding the record for a replay must not clear the published receipt.
    drop(writer);
    let writer = test_writer(path);
    assert_eq!(
        writer.store.restore_pending_notice_count().await.unwrap(),
        0
    );
    stage_for_display(&writer, record()).await;
    assert_eq!(
        publish_pending_with(&writer, |_| async {
            panic!("duplicate display_record_ready.v1")
        })
        .await
        .unwrap(),
        None
    );
    assert!(writer.outbox.lock().reads.due(Instant::now()).is_none());
}

#[tokio::test]
async fn unconfirmed_notice_is_announced_once_with_its_original_bytes_after_restart() {
    use crate::db::display_records;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    let PullRecord { id, bytes } = startup_record();
    assert!(writer
        .store
        .persist(id.clone(), bytes.clone())
        .await
        .unwrap());

    let conn = rusqlite::Connection::open(&path).unwrap();
    let stored_at = display_records::now_ms() - 1_000;
    // Keep storage and restart in distinct milliseconds even on a fast run.
    conn.execute(
        "UPDATE display_records SET announced_at_ms=?2 WHERE record_id=?1",
        rusqlite::params![id, stored_at],
    )
    .unwrap();
    let receipt = || {
        conn.query_row(
            "SELECT wake_acked_at_ms FROM display_records WHERE record_id=?1",
            [&id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .unwrap()
    };
    assert_eq!(receipt(), None);
    let already_read = display_records::read(&conn, &id, display_records::now_ms()).unwrap();
    assert_eq!(already_read.as_deref(), Some(bytes.as_slice()));
    drop(writer);

    let writer = test_writer(path);
    assert_eq!(
        writer.store.restore_pending_notice_count().await.unwrap(),
        1
    );
    let published = publish_pending_with(&writer, |published| {
        assert_eq!(published, id);
        assert_eq!(
            display_records::read(&conn, &published, display_records::now_ms()).unwrap(),
            already_read
        );
        assert_eq!(receipt(), None);
        std::future::ready(Ok(()))
    })
    .await
    .unwrap();
    assert_eq!(published.as_deref(), Some(id.as_str()));
    assert!(receipt().is_some_and(|at| at > stored_at));
    assert_eq!(
        writer.store.restore_pending_notice_count().await.unwrap(),
        0
    );
    assert_eq!(
        publish_pending_with(&writer, |_| async { panic!("duplicate announcement") })
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn a_late_awaited_notice_record_without_a_pointer_is_not_announced_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    let id = "notice:awaited:late";
    // The blocking storage job finished, but the request's deadline left it
    // without a pointer, so no caller authorizes publication.
    let prepared = prepare_for_display(
        &writer,
        PullRecord {
            id: id.into(),
            bytes: b"{}".to_vec(),
        },
    )
    .await;
    assert_eq!(prepared.as_deref(), Some(id));
    drop(writer);
    let writer = test_writer(path);
    assert_eq!(
        writer.store.restore_pending_notice_count().await.unwrap(),
        0
    );
    assert_eq!(
        publish_pending_with(&writer, |_| async { panic!("late draft was announced") })
            .await
            .unwrap(),
        None
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_awaited_record_announcement_does_not_block_the_next_record() {
    let dir = tempfile::tempdir().unwrap();
    let writer = test_writer(dir.path().join("aft.db"));
    let record = |id: &str| PullRecord {
        id: id.into(),
        bytes: b"{}".to_vec(),
    };
    let first = "notice:awaited:01";
    let second = "notice:awaited:02";
    for id in [first, second] {
        stage_for_display(&writer, record(id)).await;
    }
    assert_eq!(
        publish_pending_with(&writer, |id| async move {
            assert_eq!(id, first);
            Err("injected")
        })
        .await,
        Err("injected")
    );
    assert_eq!(
        publish_pending_with(&writer, |id| async move {
            assert_eq!(id, second);
            Ok(())
        })
        .await
        .unwrap()
        .as_deref(),
        Some(second)
    );
    assert_eq!(
        publish_pending_with(&writer, |_| async {
            panic!("record must wait for its backoff")
        })
        .await
        .unwrap(),
        None
    );
    tokio::time::advance(Duration::from_millis(100)).await;
    assert_eq!(
        publish_pending_with(&writer, |id| async move {
            assert_eq!(id, first);
            Ok(())
        })
        .await
        .unwrap()
        .as_deref(),
        Some(first)
    );
}

#[tokio::test]
async fn no_awaited_announcement_needs_no_idle_sqlite_query() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("still-unopened.db");
    let writer = test_writer(path.clone());
    assert_eq!(
        publish_pending_with(&writer, |_| async { panic!("no record") })
            .await
            .unwrap(),
        None
    );
    assert!(
        !path.exists(),
        "the empty in-memory count must bypass the store"
    );
}

#[tokio::test]
async fn notice_records_no_write_or_announcement_queued_before_views_publish() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    let conn = crate::db::open(&path).unwrap();
    let record = || {
        pull(
            "broca",
            "session",
            "aft:bash:bash-gated",
            NoticeBody::new("bash_finished:1", None, Default::default()),
        )
        .unwrap()
    };
    let id = record().id;
    let ready = NoticeViewsReady::default();
    let waiting = stage_after_views(&writer, record(), &ready, Duration::from_secs(5));
    tokio::pin!(waiting);
    std::future::poll_fn(|cx| {
        use std::future::Future;
        assert!(waiting.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    assert!(
        crate::db::display_records::read(&conn, &id, crate::db::display_records::now_ms())
            .unwrap()
            .is_none()
    );
    assert!(writer.outbox.lock().reads.due(Instant::now()).is_none());
    confirm_notice_views(&ready);
    waiting.await;
    assert_eq!(
        writer.outbox.lock().reads.due(Instant::now()).as_deref(),
        Some(id.as_str())
    );
}

#[tokio::test]
async fn notice_record_waits_in_memory_when_views_arrive_after_startup_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    let conn = crate::db::open(&path).unwrap();
    let ready = NoticeViewsReady::default();
    let record = startup_record();
    let id = record.id.clone();
    let expected = record.bytes.clone();
    stage_after_views(&writer, record, &ready, Duration::ZERO).await;

    let read = || {
        crate::db::display_records::read(&conn, &id, crate::db::display_records::now_ms()).unwrap()
    };
    let due = || writer.outbox.lock().reads.due(Instant::now());
    assert!(read().is_none());
    assert!(due().is_none());
    assert!(stage_pending(&writer, &ready, Duration::from_secs(5))
        .now_or_never()
        .is_none());

    confirm_notice_views(&ready);
    assert!(tokio::time::timeout(
        Duration::from_secs(10),
        stage_pending(&writer, &ready, Duration::from_secs(5)),
    )
    .await
    .expect("publication should release the deferred notice"));
    assert_eq!(read(), Some(expected));
    assert_eq!(due().as_deref(), Some(id.as_str()));
}

#[tokio::test]
async fn pending_notice_records_are_discarded_when_views_never_publish() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    let conn = crate::db::open(&path).unwrap();
    let ready = NoticeViewsReady::default();
    let record = startup_record();
    let id = record.id.clone();
    stage_after_views(&writer, record, &ready, Duration::ZERO).await;
    fail_notice_views(&ready, "bus_worker_stopped");
    confirm_notice_views(&ready);
    stage_after_views(&writer, startup_record(), &ready, Duration::ZERO).await;

    assert_eq!(
        stage_pending(&writer, &ready, Duration::from_secs(5)).now_or_never(),
        Some(false),
        "permanent failure discards queued records and closes further admission",
    );
    assert!(
        crate::db::display_records::read(&conn, &id, crate::db::display_records::now_ms())
            .unwrap()
            .is_none()
    );
    assert!(writer.outbox.lock().reads.due(Instant::now()).is_none());
}

fn startup_record() -> PullRecord {
    pull(
        "broca",
        "session",
        "aft:bash:bash-startup",
        NoticeBody::new("bash_finished:1", None, Default::default()),
    )
    .unwrap()
}

#[tokio::test]
async fn notice_record_is_announced_when_contended_outbox_unlocks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    let conn = crate::db::open(&path).unwrap();
    let record = pull(
        "broca",
        "session",
        "aft:bash:bash-contended",
        NoticeBody::new("bash_finished:1", None, Default::default()),
    )
    .unwrap();
    let id = record.id.clone();
    let expected = record.bytes.clone();
    let mut held = writer.outbox.lock();
    stage_with_contention(&writer, record, Duration::from_secs(5), || {
        assert!(held.reads.due(Instant::now()).is_none());
        assert_eq!(
            crate::db::display_records::read(&conn, &id, crate::db::display_records::now_ms())
                .unwrap(),
            Some(expected.clone()),
            "the write finished while the outbox was locked",
        );
        drop(held);
    })
    .await;

    let (due, bytes) = {
        let now = Instant::now();
        let mut outbox = writer.outbox.lock();
        let due = outbox.reads.due(now).expect("notice wake must be queued");
        let bytes = outbox.reads.read(&due, now).unwrap();
        (due, bytes)
    };
    assert_eq!(due, id);
    assert_eq!(bytes, expected);
    announce_retained(&writer, due, bytes, async { Ok(()) })
        .await
        .unwrap();
    let mut outbox = writer.outbox.lock();
    outbox.reads.published(&id, true, Instant::now());
    assert!(outbox.reads.due(Instant::now()).is_none());
}

#[tokio::test]
async fn notice_records_persist_before_wake_and_display_read_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let writer = test_writer(path.clone());
    let record = pull(
        "broca",
        "session",
        "aft:bash:bash-demo",
        NoticeBody::new(
            "bash_finished:1",
            Some("aft:bash-task:bash-demo".into()),
            Default::default(),
        ),
    )
    .unwrap();
    let id = record.id.clone();
    let expected = record.bytes.clone();
    stage(&writer, record, Duration::from_secs(5)).await;
    let now = Instant::now();
    let pulled = writer.outbox.lock().reads.read(&id, now).unwrap();
    assert_eq!(pulled, expected);
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        crate::db::display_records::read(&conn, &id, crate::db::display_records::now_ms()).unwrap(),
        Some(expected.clone())
    );
    announce_retained(&writer, id.clone(), pulled, async {
        assert_eq!(
            crate::db::display_records::read(&conn, &id, crate::db::display_records::now_ms())
                .unwrap(),
            Some(expected.clone())
        );
        Ok(())
    })
    .await
    .unwrap();
    drop(conn);
    drop(writer);
    let restarted = test_writer(path);
    let principal = Principal::Reserved {
        module_id: "reader".into(),
    };
    let args = json!({"record_id":id});
    let bytes = read_for_reader(
        &restarted,
        Some(&principal),
        Some("reader"),
        args.clone(),
        now,
        crate::db::display_records::now_ms(),
    )
    .await
    .unwrap();
    assert_eq!(bytes, expected);
    assert_eq!(
        serde_json::from_slice::<NoticeWrite>(&bytes)
            .unwrap()
            .send_id,
        "aft:bash:bash-demo"
    );
    assert_eq!(
        read_for_reader(
            &restarted,
            Some(&principal),
            None,
            args,
            now,
            crate::db::display_records::now_ms()
        )
        .await
        .unwrap_err(),
        cortexkit_role_tool_display::not_ready()
    );
}
