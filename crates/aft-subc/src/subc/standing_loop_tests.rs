//! Tests for serving binds and health while the standing actor is busy.

use super::test_support::*;
use super::*;


#[tokio::test]
async fn standing_tick_skips_busy_lifecycle_and_acks_another_root_bind() {
    let (dir, busy_root) = test_root("standing-busy-lifecycle");
    let healthy_path = dir.path().join("healthy-root");
    std::fs::create_dir_all(&healthy_path).unwrap();
    let healthy_root = ProjectRootId::from_path(&healthy_path).unwrap();
    let app = crate::test_app();
    let executor = Arc::new(Executor::new());
    let index = crate::config::IndexConfig {
        roots: vec![
            crate::config::IndexRootConfig {
                path: busy_root.as_path().to_string_lossy().into_owned(),
                indexes: vec![crate::config::IndexKind::Search],
            },
            crate::config::IndexRootConfig {
                path: healthy_root.as_path().to_string_lossy().into_owned(),
                indexes: vec![crate::config::IndexKind::Search],
            },
        ],
    };
    let busy_ctx = Arc::new(AppContext::from_app(
        Arc::clone(&app),
        Config {
            project_root: Some(busy_root.as_path().to_path_buf()),
            storage_dir: Some(dir.path().join("storage")),
            index,
            ..Config::default()
        },
    ));
    busy_ctx.set_canonical_cache_root(busy_root.as_path().to_path_buf());
    busy_ctx.set_harness(crate::harness::Harness::Opencode);
    executor.register_actor(busy_root.clone(), Arc::clone(&busy_ctx));
    let actor = Arc::new(standing::StandingActor::new(
        Arc::clone(&app),
        Arc::clone(&executor),
    ));
    actor.begin_session_bind(&busy_ctx);
    let held_ctx = Arc::clone(&busy_ctx);
    let (held_tx, held_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let holder = std::thread::spawn(move || {
        held_ctx.run_if_subc_bound_generation(held_ctx.configure_generation(), || {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
    });
    held_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let tick_actor = Arc::clone(&actor);
    let (tick_tx, tick_rx) = crossbeam_channel::bounded(1);
    let tick = std::thread::spawn(move || {
        tick_actor.tick();
        tick_tx.send(()).unwrap();
    });
    let tick_result = tick_rx.recv_timeout(Duration::from_secs(30));
    let (mut daemon, module) = tokio::io::duplex(64 * 1024);
    let fixture_path = dir.path().to_path_buf();
    let loop_executor = Arc::clone(&executor);
    let module_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (read, write) = tokio::io::split(module);
        runtime.block_on(run_module_loop(
            read,
            write,
            &fixture_path.join("absent-connection.json"),
            app,
            loop_executor,
            |request, ctx| {
                if request.command == "configure" {
                    crate::commands::configure::handle_configure(&request, ctx)
                } else {
                    Response::success(request.id, json!({}))
                }
            },
            Some(test_support::bind_config_without_indexes(&fixture_path)),
            false,
            usize::MAX,
            None,
            &fixture_path.join("storage"),
            QuiescedLsp::ReapInBackground,
            None,
            Some(actor),
            None,
        ))
    });
    let bind_result: Result<(), String> = async {
        let hello = tokio::time::timeout(Duration::from_secs(30), read_frame(&mut daemon))
            .await
            .map_err(|_| "ModuleHello blocked".to_string())?
            .map_err(|e| e.to_string())?
            .unwrap();
        assert_eq!(hello.header.ty, FrameType::Hello);
        let ack = Frame::build(
            FrameType::HelloAck,
            control_flags(),
            0,
            0,
            HELLO_CORR,
            b"{}".to_vec(),
        )
        .unwrap();
        write_frame(&mut daemon, &ack)
            .await
            .map_err(|e| e.to_string())?;
        let bind = {
            let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
                route_channel: 75,
                epoch: 1,
                target: RouteTarget::ToolProvider {
                    module_id: "aft".into(),
                },
                identity: subc_protocol::BindIdentity::new(
                    "opencode",
                    "standing-busy-root-isolation",
                ),
                principal: Some(subc_protocol::Principal::Direct),
                consumer_capabilities: None,
                admission_facts: Default::default(),
                scope: None,
                role_versions: None,
                call_mode: None,
            })
            .unwrap();
            bind["identity"]["project_root"] = serde_json::json!(healthy_root.as_path());

            bind
        };
        let bind = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            75,
            serde_json::to_vec(&bind).unwrap(),
        )
        .unwrap();
        write_frame(&mut daemon, &bind)
            .await
            .map_err(|e| e.to_string())?;
        let reply = tokio::time::timeout(ROUTE_BIND_DEADLINE, read_frame(&mut daemon))
            .await
            .map_err(|_| {
                "healthy bind exceeded deadline while another lifecycle was held".to_string()
            })?
            .map_err(|e| e.to_string())?
            .unwrap();
        if reply.header.ty != FrameType::Response || reply.header.corr != 75 {
            return Err(format!("bind must be acknowledged, not refused: {reply:?}"));
        }
        if !matches!(
            serde_json::from_slice::<ModuleControlResponse>(&reply.body).unwrap(),
            ModuleControlResponse::RouteBindAck {}
        ) {
            return Err("expected RouteBindAck".into());
        }
        Ok(())
    }
    .await;
    // Release before teardown even on the baseline: this is a finite model
    // of the permanent recursive hold seen in production, not a hung suite.
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    tick.join().unwrap();
    drop(daemon);
    module_thread.join().unwrap().unwrap();
    let settled = executor.submit_async(
        healthy_root,
        Lane::Mutating,
        "standing-busy-root-settled".into(),
        Box::new(|_| Response::success("standing-busy-root-settled", json!({}))),
    );
    tokio::time::timeout(Duration::from_secs(30), settled)
        .await
        .unwrap()
        .unwrap();
    drop(executor);
    tick_result
        .expect("standing tick must skip a busy lifecycle, not hold reconciliation waiting for it");
    bind_result
        .expect("an unrelated busy lifecycle must not prevent successful bind acknowledgement");
}

#[tokio::test]
async fn standing_actor_lock_contention_does_not_block_route_binds_or_health() {
    let (dir, root) = test_root("standing-frame-isolation");
    let app = crate::test_app();
    let executor = Arc::new(Executor::new());
    let ctx = Arc::new(AppContext::from_app(
        Arc::clone(&app),
        Config {
            project_root: Some(root.as_path().to_path_buf()),
            storage_dir: Some(dir.path().join("storage")),
            index: crate::config::IndexConfig {
                roots: vec![crate::config::IndexRootConfig {
                    path: root.as_path().to_string_lossy().into_owned(),
                    indexes: vec![crate::config::IndexKind::Search],
                }],
            },
            ..Config::default()
        },
    ));
    ctx.set_canonical_cache_root(root.as_path().to_path_buf());
    ctx.set_harness(crate::harness::Harness::Opencode);
    executor.register_actor(root.clone(), Arc::clone(&ctx));
    let actor = Arc::new(standing::StandingActor::new(
        Arc::clone(&app),
        Arc::clone(&executor),
    ));
    // This fixture needs a real standing publisher: an empty startup is
    // deliberately no longer a dependency of the bind ACK.
    actor.begin_session_bind(&ctx);
    let held_actor = Arc::clone(&actor);
    let observed_actor = Arc::clone(&actor);
    let (held_tx, held_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    let holder = std::thread::spawn(move || {
        held_actor.hold_locks_for_test(|| {
            held_tx.send(()).unwrap();
            let _ = release_rx.recv();
        })
    });
    held_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    let (mut daemon, module) = tokio::io::duplex(64 * 1024);
    let fixture_path = dir.path().to_path_buf();
    // Production keeps the executor outside the module loop through its
    // teardown. Retain that owner here too, rather than dropping the final
    // executor handle from a finishing bind worker.
    let loop_executor = Arc::clone(&executor);
    // A separate current-thread runtime reproduces the production transport.
    // The test's deadline must still run if that frame thread takes a lock.
    let module_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (read, write) = tokio::io::split(module);
        runtime.block_on(run_module_loop(
            read,
            write,
            &fixture_path.join("absent-connection.json"),
            app,
            loop_executor,
            |request, ctx| {
                if request.command == "configure" {
                    crate::commands::configure::handle_configure(&request, ctx)
                } else {
                    Response::success(request.id, json!({}))
                }
            },
            Some(test_support::bind_config_without_indexes(&fixture_path)),
            false,
            usize::MAX,
            None,
            &fixture_path.join("storage"),
            QuiescedLsp::ReapInBackground,
            None,
            Some(actor),
            None,
        ))
    });
    let while_held: Result<(), String> = async {
        let hello = tokio::time::timeout(Duration::from_secs(30), read_frame(&mut daemon))
            .await
            .map_err(|_| "ModuleHello blocked".to_string())?
            .map_err(|e| e.to_string())?
            .unwrap();
        assert_eq!(hello.header.ty, FrameType::Hello);
        let ack = Frame::build(
            FrameType::HelloAck,
            control_flags(),
            0,
            0,
            HELLO_CORR,
            b"{}".to_vec(),
        )
        .unwrap();
        write_frame(&mut daemon, &ack)
            .await
            .map_err(|e| e.to_string())?;
        let bind = {
            let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
                route_channel: 71,
                epoch: 1,
                target: RouteTarget::ToolProvider {
                    module_id: "aft".into(),
                },
                identity: subc_protocol::BindIdentity::new("opencode", "standing-isolation"),
                principal: Some(subc_protocol::Principal::Direct),
                consumer_capabilities: None,
                admission_facts: Default::default(),
                scope: None,
                role_versions: None,
                call_mode: None,
            })
            .unwrap();
            bind["identity"]["project_root"] = serde_json::json!(root.as_path());

            bind
        };
        let bind = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            71,
            serde_json::to_vec(&bind).unwrap(),
        )
        .unwrap();
        write_frame(&mut daemon, &bind)
            .await
            .map_err(|e| e.to_string())?;
        let health = Frame::build(
            FrameType::Request,
            control_flags(),
            0,
            0,
            72,
            serde_json::to_vec(&ModuleControlRequest::HealthCheck {}).unwrap(),
        )
        .unwrap();
        write_frame(&mut daemon, &health)
            .await
            .map_err(|e| e.to_string())?;
        let health_reply = tokio::time::timeout(Duration::from_secs(30), read_frame(&mut daemon))
            .await
            .map_err(|_| "health reply blocked on standing actor locks".to_string())?
            .map_err(|e| e.to_string())?
            .unwrap();
        assert_eq!(
            (health_reply.header.ty, health_reply.header.corr),
            (FrameType::Response, 72)
        );
        // A bind needing the standing handoff cannot succeed while it is
        // locked, but it must be refused before the daemon's relay expires.
        let bind_reply = tokio::time::timeout(DAEMON_BIND_RELAY_TIMEOUT, read_frame(&mut daemon))
            .await
            .map_err(|_| {
                "route bind was not answered before the daemon relay deadline".to_string()
            })?
            .map_err(|e| e.to_string())?
            .unwrap();
        assert_eq!(
            (bind_reply.header.ty, bind_reply.header.corr),
            (FrameType::Error, 71)
        );
        Ok(())
    }
    .await;
    let _ = release_tx.send(());
    holder.join().unwrap();
    let recovery: Result<(), String> = if while_held.is_ok() {
        async {
            let bind = {
                let mut bind = serde_json::to_value(ModuleControlRequest::RouteBind {
                    route_channel: 73,
                    epoch: 1,
                    target: RouteTarget::ToolProvider {
                        module_id: "aft".into(),
                    },
                    identity: subc_protocol::BindIdentity::new("opencode", "standing-recovery"),
                    principal: Some(subc_protocol::Principal::Direct),
                    consumer_capabilities: None,
                    admission_facts: Default::default(),
                    scope: None,
                    role_versions: None,
                    call_mode: None,
                })
                .unwrap();
                bind["identity"]["project_root"] = serde_json::json!(root.as_path());

                bind
            };
            let frame = Frame::build(
                FrameType::Request,
                control_flags(),
                0,
                0,
                73,
                serde_json::to_vec(&bind).unwrap(),
            )
            .unwrap();
            write_frame(&mut daemon, &frame)
                .await
                .map_err(|e| e.to_string())?;
            // Releasing the standing actor's locks first lets the work they
            // held back finish: the actor's one-time startup reconciliation,
            // which creates and migrates a fresh aft.db, and the configure of
            // the bind refused above, which still occupies this project
            // root's executor lane, so this bind queues behind it. Neither
            // waits on a timer, but creating the database is disk-bound and
            // has taken seconds on a loaded machine, so wait for the reply
            // itself. DAEMON_BIND_RELAY_TIMEOUT only guards against a hang:
            // AFT answers or refuses every bind by ROUTE_BIND_DEADLINE,
            // which is shorter.
            let response = tokio::time::timeout(DAEMON_BIND_RELAY_TIMEOUT, read_frame(&mut daemon))
                .await
                .map_err(|_| {
                    "route bind was not answered after releasing standing locks".to_string()
                })?
                .map_err(|e| e.to_string())?
                .unwrap();
            assert_eq!(
                (response.header.ty, response.header.corr),
                (FrameType::Response, 73)
            );
            assert!(matches!(
                serde_json::from_slice::<ModuleControlResponse>(&response.body).unwrap(),
                ModuleControlResponse::RouteBindAck {}
            ));
            // The bind succeeded because the held-back reconciliation ran
            // to completion on release, not because something gave up on it.
            if !observed_actor.startup_reconciled_for_test() {
                return Err(
                    "route bind was acknowledged before the startup reconciliation finished".into(),
                );
            }
            Ok(())
        }
        .await
    } else {
        Ok(())
    };
    // Closing the transport also makes the baseline failure safe: release
    // locks and let the real loop tear down before asserting the deadline.
    drop(daemon);
    let _ = module_thread.join().unwrap();
    let settled = executor.submit_async(
        root,
        Lane::Mutating,
        "standing-test-settled".into(),
        Box::new(|_| Response::success("standing-test-settled", json!({}))),
    );
    // This job starts only after the root's earlier jobs have finished. The
    // bind's configure tail may be one of them, and it waits for the
    // post-bind open of a fresh aft.db. That open is disk-bound and has no
    // fixed duration, so the timeout only catches a hang.
    const SETTLE_HANG_GUARD: Duration = Duration::from_secs(30);
    tokio::time::timeout(SETTLE_HANG_GUARD, settled)
        .await
        .expect("released bind work must settle before executor teardown")
        .unwrap();
    drop(executor);
    while_held.expect("standing maintenance must never park the frame loop");
    recovery.expect("releasing standing locks must restore successful route binds");
}

#[cfg(test)]
use aft_engine::test_bridge::display_data::AppContextTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::display_data::RetrySlotTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::search_misc::BuildInputsTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::search_misc::LspClientTestExt as _;
#[cfg(test)]
use aft_engine::test_bridge::search_misc::LspManagerTestExt as _;
#[cfg(test)]
#[cfg(not(windows))]
use aft_engine::test_bridge::search_misc::WatcherCountersSnapshotTestExt as _;

#[cfg(test)]
#[cfg(not(windows))]
use aft_engine::test_bridge::search_misc::WatcherExclusionPlanningSnapshotTestExt as _;
