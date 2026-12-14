#[tokio::test(flavor = "current_thread")]
async fn macos_permission_startup_db_contention_does_not_block_runtime_polling() {
    use tokio::sync::oneshot;
    use tokio::time::{sleep, timeout_at, Instant};

    struct LockBeforeDelete {
        acquire: std::sync::mpsc::Sender<()>,
        acquired: StdMutex<Option<oneshot::Receiver<()>>>,
        deleting: StdMutex<Option<oneshot::Sender<Instant>>>,
    }
    impl ConsentTransport for LockBeforeDelete {
        fn call(&self, call: ConsentCall) -> ConsentFuture {
            assert_eq!(call.method, "consent.withdraw");
            self.acquire.send(()).unwrap();
            let acquired = self.acquired.lock().unwrap().take().unwrap();
            let deleting = self.deleting.lock().unwrap().take().unwrap();
            Box::pin(async move {
                acquired.await.unwrap();
                // Start measuring only once cleanup can proceed to the contended DELETE.
                deleting.send(Instant::now()).unwrap();
                Ok(json!({}))
            })
        }
    }

    let _lock = CONSENT_TEST_LOCK.lock().await;
    for before_delete in [false, true] {
        let stage = if before_delete { "delete" } else { "read" };
        let f = fixture(FakeCingulate::up());
        let db = f.ctx.db().unwrap();
        db.lock().unwrap().execute(
            "INSERT INTO macos_permission_cards(folder,program,call_key,selector,project_root,session,elicitation_id)
             VALUES ('folder','program','key',?1,'/root','session','id')",
            [serde_json::to_string(&selector(f.head.scope.as_ref().unwrap())).unwrap()],
        ).unwrap();
        let (acquire, requested) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (locked, acquired) = oneshot::channel();
        let holder_db = Arc::clone(&db);
        let deadline = Instant::now() + Duration::from_secs(30);
        let holder = std::thread::spawn(move || {
            requested
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("cleanup test did not ask the holder to lock the database");
            let _guard = holder_db.lock().unwrap();
            locked.send(()).unwrap();
            // A blocking regression can stall Tokio's timer; release from this thread anyway.
            released
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .is_ok()
        });
        let deleting = if before_delete {
            let (deleting, started) = oneshot::channel();
            install_test_transport(Some(Arc::new(LockBeforeDelete {
                acquire,
                acquired: StdMutex::new(Some(acquired)),
                deleting: StdMutex::new(Some(deleting)),
            })));
            Some(started)
        } else {
            acquire.send(()).unwrap();
            timeout_at(deadline, acquired)
                .await
                .expect("database holder did not acquire the lock before the read")
                .unwrap();
            None
        };
        let start = Instant::now();
        let mut cleanup = tokio::spawn(withdraw_macos_permission_cards(Arc::clone(&db)));
        let start = if let Some(deleting) = deleting {
            timeout_at(deadline, deleting)
                .await
                .expect("cleanup did not reach the contended delete")
                .unwrap()
        } else {
            start
        };
        tokio::select! {
            _ = sleep(Duration::from_millis(50)) => {},
            result = &mut cleanup => panic!("cleanup finished during the contended {stage}: {result:?}"),
        }
        let elapsed = start.elapsed();
        assert!(
            release.send(()).is_ok(),
            "runtime did not release the database holder in time ({stage})"
        );
        // Joining a live holder here could block the thread that must poll cleanup.
        timeout_at(deadline, async {
            while !holder.is_finished() {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("database holder did not exit in time ({stage})"));
        assert!(
            holder.join().unwrap(),
            "database holder timed out during the contended {stage}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "runtime stopped polling during the contended {stage}"
        );
        assert_eq!(
            timeout_at(deadline, cleanup)
                .await
                .unwrap_or_else(|_| panic!(
                    "cleanup did not finish after releasing the database ({stage})"
                ))
                .unwrap()
                .unwrap(),
            1
        );
        assert_eq!(
            db.lock()
                .unwrap()
                .query_row("SELECT count(*) FROM macos_permission_cards", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
