//! The daemon frame loop and its ordering of ingress, completions, and maintenance.

use super::*;

/// Cadence for the loop's deadline-driven drain work (retry-buffer flush,
/// bg-wake emission, maintenance submission). Checked at the top of every
/// loop turn so busy select arms cannot starve it.
pub(super) const DRAIN_TICK_PERIOD: Duration = Duration::from_millis(250);

/// Keep reliable Push bursts from monopolizing the current-thread subc loop;
/// any remaining must-deliver frames stay queued for the next loop turn.
pub(super) const RELIABLE_PUSH_DRAIN_BUDGET: usize = 32;

/// Runs the `ModuleHello` → `HelloAck` sequence and the control/route loop.
/// Stops on connection EOF, channel-0 Goodbye, or an executor response that requests whole-connection teardown.
pub(super) async fn run_module_loop_with_task_scopes(
    mut read: Box<dyn AsyncRead + Unpin + Send>,
    mut write: Box<dyn AsyncWrite + Unpin + Send>,
    connection_file_path: &Path,
    shared_app: Arc<App>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
    allow_native_passthrough: bool,
    tool_response_body_limit: usize,
    lifecycle_probe: Option<SubcTestLifecycleProbe>,
    storage_dir: &Path,
    startup_ctx: Option<Arc<AppContext>>,
    connection_end_lsp: QuiescedLsp,
    runtime_metrics: Option<Arc<DispatchPathMetrics>>,
    using_registration: bool,
    #[cfg(test)] standing_actor_override: Option<Arc<standing::StandingActor>>,
    #[cfg(test)] mut watchdog_test: Option<stall_watchdog::FrameLoopTestHooks>,
) -> Result<ModuleLoopExit, SubcError> {
    let spawn_role = readiness::SpawnRole::from_process_env();
    let manage_settings = startup_ctx.is_some();
    let remote_bash = remote_calls::RunningBash::default();
    let _revoke_reader = permissions::start_revoke_reader(
        connection_file_path,
        shared_app.clone(),
        executor.clone(),
        remote_bash.clone(),
        storage_dir,
        using_registration,
    );
    let hello = settings::negotiate(
        &mut read,
        &mut write,
        manage_settings,
        using_registration,
        shared_app.grant_revoke_gate(),
    )
    .await?;
    let (gated, project_views) = hello.settings_modes(manage_settings);
    let settings_approval = hello.settings_approval();
    let rich_ui_proofs = hello.rich_ui;
    let hello_at = hello.at;

    let dispatch_path_metrics = task_scope_runtime::initial_dispatch_metrics(
        runtime_metrics,
        &executor,
        lifecycle_probe.as_ref(),
    );
    shared_app.set_subc_connection_file(connection_file_path.to_path_buf());

    #[cfg(test)]
    let dispatch_path_metrics = watchdog_test
        .as_ref()
        .map(|hooks| Arc::clone(&hooks.metrics))
        .unwrap_or(dispatch_path_metrics);
    let _progress_lifetime = drain::ProgressLifetimeGuard::new(Arc::clone(&dispatch_path_metrics));
    let step_order = &dispatch_path_metrics.step_order;
    // Lives until this function returns, i.e. for the whole attached session,
    // including teardown. Dropping it stops the thread.
    #[cfg(test)]
    let watchdog_config = watchdog_test.as_mut().and_then(|hooks| hooks.config.take());
    #[cfg(not(test))]
    let watchdog_config = None;
    let _stall_watchdog = spawn_stall_watchdog(
        &dispatch_path_metrics,
        &executor,
        storage_dir,
        watchdog_config,
    );
    let (writer_tx, writer_rx) = mpsc::channel::<WriterFrame>(WRITER_QUEUE_CAPACITY);
    let (pong_tx, pong_rx) = mpsc::channel::<WriterFrame>(WRITER_QUEUE_CAPACITY);
    let writer_task = spawn_writer_task(
        write,
        writer_rx,
        pong_rx,
        Arc::clone(&dispatch_path_metrics),
    );
    let (ledger_edge, mut ledger_ready_rx) = tool_provider::LedgerEdge::new();
    #[cfg(all(test, unix))]
    let _ = consent_withdraw_wire_tests::TEST_LEDGER_EDGE.try_with(|slot| {
        assert!(slot.set(Arc::downgrade(&ledger_edge)).is_ok());
    });
    let raw_writer_tx = writer_tx.clone();
    let (writer_tx, mut ledger_writer_task) = ledger_edge.proxy(
        writer_tx,
        Arc::clone(&executor),
        Arc::clone(&dispatch_path_metrics),
    );
    #[cfg(test)]
    if let Some(observer) = watchdog_test
        .as_ref()
        .and_then(|hooks| hooks.writer_setup.as_ref())
    {
        observer(writer_tx.clone());
    }
    let control_replies = readiness::PendingControlReplies::default();
    let dependencies =
        health::dependencies::Dependencies::from_hello_ack(hello.ack.as_ref(), manage_settings);
    let (negotiated_ver, advertised_ops) = hello.ack.map_or((PROTOCOL_VERSION, vec![]), |ack| {
        (ack.negotiated_ver, ack.subc_ops)
    });
    let control = Arc::new(readiness::DaemonControl::new(
        writer_tx.clone(),
        Arc::clone(&dispatch_path_metrics),
        negotiated_ver,
        advertised_ops,
        hello.provides,
        control_replies.clone(),
        HELLO_CORR + 1,
    ));
    if registration::module_consumer_allowed() {
        control.approval_line.allow_client(connection_file_path);
    }
    runner_notices::live_epoch::install(&control);
    let claim_lifetime =
        task_scope_runtime::start_claim_services(using_registration, &control, storage_dir)?;
    // A dedicated reader keeps frame reads intact across a settings timeout.
    let (reader_tx, mut reader_rx) = mpsc::channel::<Result<DecodedFrame, SubcError>>(256);
    let reader_task = spawn_reader_task(read, reader_tx);
    let session = if gated {
        match settings::wait_for_first_view(
            &control,
            startup_ctx.as_ref().expect("gated startup context"),
            (user_config_path.as_deref(), project_views),
            &mut reader_rx,
            &control_replies,
            &writer_tx,
            &dispatch_path_metrics,
        )
        .await?
        {
            Ok(session) => Some(session),
            Err(exit) => return Ok(exit),
        }
    } else {
        None
    };
    let _legacy_settings = startup_ctx.as_ref().filter(|_| !gated).map(|ctx| {
        settings::LegacySettings::watch(user_config_path.as_deref(), ctx, &executor, &control)
    });
    let _local_settings = session
        .as_ref()
        .and_then(settings::Session::watch_local_file);
    let _approved_config = startup_ctx
        .as_ref()
        .filter(|_| gated)
        .map(|ctx| ctx.config_unpinned());
    if let Some(ctx) = startup_ctx.as_ref() {
        settings::initialize_storage(shared_app.clone(), storage_dir);
        crate::engram_catalog::refresh_catalog(storage_dir);
        if !gated {
            settings::legacy_catalog(&control);
        }
        settings::initialize_task_cleanup(ctx, storage_dir);
    }
    let approval_watch = settings::ApprovalWatch::start(settings_approval, &shared_app, &control);
    let settings_notes = settings::EditNotes::start(&shared_app, &control);
    let settings_worker = session.clone().map(|session| {
        let control = control.clone();
        let executor = executor.clone();
        tokio::spawn(async move { session.run(control, executor).await })
    });
    let run_scopes = Arc::new(run_scope::RunScopes::new(control.clone()));
    let agent_commands = registration::identity_ready().then(|| {
        let control = control.clone();
        crate::agent_commands::connect(move |batch| {
            let control = control.clone();
            async move { control.agent_commands(batch).await }
        })
    });
    let gh_relay = crate::gh_shim_relay::GhRelay::new(connection_file_path.to_path_buf());
    let (mut speech_runtime, speech) = speech_startup::readiness(&control);
    control.speech.get_or_init(|| speech.clone());
    let (scope_describes, mut scopes_ended_rx, mut scope_describe_task) =
        scope_describe::start_for_speech(
            control.clone(),
            executor.clone(),
            run_scopes.clone(),
            speech.clone(),
        );
    let _ = speech_runtime.start(
        storage_dir,
        &gh_relay,
        &control,
        scope_describes.speech_end_notice(),
        #[cfg(test)]
        watchdog_test
            .as_mut()
            .and_then(|hooks| hooks.before_speech_open.take()),
    );
    #[cfg(feature = "test-hooks")]
    if let Some(probe) = &lifecycle_probe {
        probe.observe_speech_startup(speech.clone());
    }
    let (run_ready_tx, mut run_ready_rx) = mpsc::unbounded_channel();
    let readiness_task = readiness::spawn(control.clone(), spawn_role, hello_at, session.clone());

    let shutdown = Arc::new(Notify::new());
    // Check the drain deadline before each turn: a saturated arm in the biased
    // select could starve a timer and leave backpressured reliable frames in
    // the retry buffer past their delivery deadline.
    // The sleep_until arm only wakes an otherwise-idle loop.
    let mut next_drain_at = tokio::time::Instant::now() + DRAIN_TICK_PERIOD;
    let mut next_maintenance_at = next_drain_at;
    let checkpoint_sweep_interval = std::time::Duration::from_secs(60 * 60);
    let mut next_checkpoint_sweep_at = tokio::time::Instant::now() + checkpoint_sweep_interval;
    let mut checkpoint_sweep: Option<tokio::task::JoinHandle<()>> = None;
    let mut root_presence = RootPresenceProbe::new();
    let mut orphaned_children = maintenance_probes::OrphanedChildrenProbe::new();
    let standing_actor = Arc::new(
        standing::StandingActor::new(Arc::clone(&shared_app), Arc::clone(&executor))
            .with_startup_storage_dir(storage_dir)
            .with_process_context(startup_ctx.clone()),
    );
    #[cfg(test)]
    let standing_actor = standing_actor_override.unwrap_or(standing_actor);
    let standing_for_worker = Arc::clone(&standing_actor);
    let mut standing_startup_pending = true;
    let standing_worker = standing::StandingWorker::start(move || {
        // Startup also opens the standing database. It must not hold up the
        // transport any more than a periodic reconciliation can.
        if standing_startup_pending {
            standing_for_worker.reconcile_at_startup();
            standing_startup_pending = false;
        }
        standing_for_worker.tick();
    });
    let mut next_standing_pass_at = tokio::time::Instant::now();
    let mut index_upkeep = index_upkeep::IndexUpkeep::start(
        storage_dir,
        Arc::clone(&standing_actor),
        Arc::clone(&executor),
        startup_ctx.clone(),
    );
    let (maintenance_tx, mut maintenance_rx) = mpsc::channel::<MaintenanceCompletion>(256);
    // Completions of binds replayed by the identity retry; see
    // `finish_identity_replay`.
    let (identity_replay_done_tx, mut identity_replay_done_rx) =
        mpsc::unbounded_channel::<IdentityReplayDone>();
    let (bash_deferred_tx, mut bash_deferred_rx) =
        mpsc::channel::<bash::BashDeferredCompletion>(256);
    let (deferred_response_tx, mut deferred_response_rx) =
        mpsc::unbounded_channel::<PendingSubcResponse>();
    let deferred_wake = crate::pending_response::DeferredResponseWake::default();
    let deferred_response_tx = DeferredResponseSender {
        entries: deferred_response_tx,
        wake: deferred_wake.clone(),
    };
    let (bash_poll_touch_tx, mut bash_poll_touch_rx) = mpsc::channel::<ProjectRootId>(256);
    let (control_completion_tx, mut control_completion_rx) =
        mpsc::channel::<ControlCompletion>(256);
    // ACK receipts have admission-reserved slots. Configure-ready messages use
    // their own bounded channel so those reservations cannot block the very
    // work that must consume them.
    let (configure_completion_tx, mut configure_completion_rx) =
        mpsc::channel::<ControlCompletion>(WRITER_QUEUE_CAPACITY);
    let a0 = A0Egress::new(raw_writer_tx, control_completion_tx.clone())
        .with_probe(lifecycle_probe.clone());
    let mut candidate_requests = bind_candidates::CandidateRequests::default();
    let (lossy_tx, mut lossy_rx) = mpsc::channel::<LossyPushEnvelope>(1024);
    let lossy_overflow = Arc::new(push::LossyOverflow::default());
    let lossy_seq = Arc::new(AtomicU64::new(0));
    let (reliable_tx, mut reliable_rx) =
        push::ReliableIngress::channel(dispatch_path_metrics.completion_delivery.ingress.clone());
    // Serves the gh shim's bot-write relay on management routes; it dials
    // Plexus over its own connection, off the frame loop.
    let (_worker_read_service, mut worker_read_scopes) =
        crate::gh_shim_worker_broker::install(Arc::clone(&gh_relay));
    consent::install_subc_transport(connection_file_path, &shared_app);
    let _local_secret_runtime = crate::local_secret::approval::runtime_guard();
    let _expiry = consent::expiry::start(shared_app.clone(), storage_dir.join("aft.db"));
    let a0 = gh_shim_session::attach(a0, connection_file_path, &shared_app, storage_dir);
    let (bus_worker, bus_health, _spend_reporter) = task_scope_runtime::start_publication_services(
        connection_file_path,
        &shared_app,
        storage_dir,
        lifecycle_probe.as_ref(),
    );
    let push_senders = PushSenders {
        lossy_tx,
        reliable_tx,
        lossy_overflow: Arc::clone(&lossy_overflow),
        lossy_seq,
    };
    let connection_cancel = PersistentCancelSignal::new();
    let mut installed_route_epochs: HashMap<u16, u32> = HashMap::new();
    let mut routes: HashMap<RouteChannel, RouteIdentity> = HashMap::new();
    let mut management_routes: HashMap<RouteChannel, ManagementIdentity> = HashMap::new();
    let mut remote_calls = remote_calls::Service::new(
        control.clone(),
        writer_tx.clone(),
        dispatch_path_metrics.clone(),
        shared_app.clone(),
        storage_dir,
        connection_file_path,
        executor.clone(),
        dispatch,
        tool_response_body_limit,
    );
    remote_calls.bash = remote_bash;
    let mut bg_subs: HashMap<RouteChannel, BgSub> = HashMap::new();
    let shells_service = shells::Service::new(shared_app.clone(), executor.clone());
    let folder_git_service = folder_git::Service::new();
    let mut bg_sub_by_session: BgSubsBySession = HashMap::new();
    let mut bg_wake_pending = BgWakePending::new();
    // Opened by the daemon's `module.draining` notice (bounded by the drain
    // deadline). While open, new bg_events subscriptions and permission asks
    // are answered at once and foreground bash waits detach to the background.
    let module_drain = drain::ModuleDrainWindow::default();
    let mut drain_progress: Option<drain::DrainProgress> = None;
    let mut bg_wake_epoch: HashMap<(ProjectRootId, crate::bash_background::TaskIdentity), u64> =
        HashMap::new();
    let mut bg_unacked_keys_by_root: HashMap<ProjectRootId, HashSet<String>> = HashMap::new();
    let mut root_channels = RootChannels::default();
    let mut project_folders = project_folders::Projects::default();
    let mut settings_waits = settings::BindWaits::default();
    let mut session_identity = SessionIdentities::default();
    let mut push_buffer = PushBuffer::default();
    let mut retry_buffer: RetryBuffer = HashMap::new();
    let mut reclaimed_routes = ReclaimedRoutes::default();
    let mut completed_tasks = push::CompletedTaskIds::default();
    let mut status_pushes = push::StatusPushes::default();
    let mut live_roots: HashMap<ProjectRootId, RootMeta> = HashMap::new();
    let mut pending_binds: HashMap<RouteChannel, PendingBind> = HashMap::new();
    let mut pending_bash_asks: HashMap<ReverseCorrKey, PendingBashAsk> = HashMap::new();
    let session_stops = stop_session::Requests::new();
    let mut next_bash_ask_corr: u64 = 1;
    let mut route_bash_cancels: HashMap<RouteChannel, bash::RouteBashCancel> = HashMap::new();
    let active_tool_calls: ActiveToolCalls = Arc::new(StdMutex::new(HashMap::new()));
    let management_waits = management_wait::Requests::default();
    let pending_deferred_setups = Arc::new(PendingDeferredSetups::default());
    let (deferred_replies, deferred_reply_task) =
        deferred_reply::Delivery::spawn(&executor, &writer_tx, &dispatch_path_metrics, &shutdown);
    let mut pending_responses = PendingSubcResponses::new(deferred_replies);
    let mut database_waits = persistence::DatabaseWaits::default();
    let health_rollup_cache = Arc::new(
        HealthRollupCache::new()
            .with_dependencies(dependencies.attach(bus_health.clone(), agent_commands.is_some()))
            .with_storage_disk(storage_dir, startup_ctx.as_deref(), bus_health),
    );
    let health_rollup_worker = HealthRollupWorker::start_for_session(
        Arc::clone(&health_rollup_cache),
        Arc::clone(&executor),
        Arc::clone(&shared_app),
        lifecycle_probe.as_ref(),
    );

    // Publish the frame loop's wake deadline before the first turn too. The
    // stall watchdog (stall_watchdog.rs) treats a loop that misses this
    // deadline as stalled, for example blocked on a lock, captures evidence and
    // fails so the supervisor restarts AFT. A loop stuck before its first
    // select must be caught the same way as a later one.
    dispatch_path_metrics.publish_frame_loop_wake_deadline(DRAIN_TICK_PERIOD);
    held_task_recovery::start_with_notices(
        shared_app.clone(),
        executor.clone(),
        push_senders.clone(),
        storage_dir.to_path_buf(),
        connection_file_path.to_path_buf(),
        Arc::clone(&dispatch_path_metrics),
    );
    // Lets a later `bash.kill_scope` find commands an earlier AFT process
    // started, without reading every saved record during the call.
    crate::bash_background::registry::BgTaskRegistry::start_saved_task_scan(storage_dir);
    let mut shell_detaches = tool_provider::ShellDetaches::default();
    let loop_result: Result<ModuleLoopExit, SubcError> = 'module_loop: loop {
        database_waits.prune_stop_fences(|| step_order.oldest_unresolved_owner());
        dispatch_path_metrics.mark_frame_loop_step("ShellDetaches::start", "", 0);
        shell_detaches.start(&ledger_edge, &executor, &routes);
        dispatch_path_metrics.mark_frame_loop_tick();
        dispatch_path_metrics.mark_frame_loop_step("logging::perf_tick", "", 0);
        #[cfg(test)]
        if let Some(hook) = watchdog_test
            .as_ref()
            .and_then(|hooks| hooks.before_turn_work.as_ref())
        {
            hook();
        }
        shared_app.set_open_route_count(routes.len() + management_routes.len());
        crate::logging::perf_tick(Some(&executor));
        dispatch_path_metrics.mark_frame_loop_step("PendingSubcResponses::poll_if_woken", "", 0);
        let ready_inspects = pending_responses.poll_if_woken(executor.as_ref(), &deferred_wake);
        for resolved in ready_inspects {
            dispatch_path_metrics.mark_frame_loop_step(
                "deliver_resolved_subc_response",
                &resolved.entry.bare_name,
                resolved.entry.corr,
            );
            if let Err(error) = pending_responses
                .replies
                .deliver(
                    &writer_tx,
                    resolved,
                    &routes,
                    &mut live_roots,
                    executor.as_ref(),
                    &active_tool_calls,
                    &shutdown,
                    &dispatch_path_metrics,
                    tool_response_body_limit,
                )
                .await
            {
                break 'module_loop Err(error);
            }
        }
        dispatch_path_metrics.mark_frame_loop_step("expire_pending_bash_asks", "", 0);
        if let Err(error) = expire_pending_bash_asks(
            &writer_tx,
            &mut pending_bash_asks,
            &routes,
            &mut live_roots,
            &mut route_bash_cancels,
            &shutdown,
            &dispatch_path_metrics,
        )
        .await
        {
            break Err(error);
        }

        // RouteBind completions are control-plane unblockers. Drain any completed
        // binds before entering other branch work so Push and maintenance bursts
        // can only add one loop-turn of latency.
        dispatch_path_metrics.mark_frame_loop_step(
            "drain_pending_route_bind_completions",
            "route_bind",
            0,
        );
        match drain_pending_route_bind_completions(
            &mut control_completion_rx,
            &mut configure_completion_rx,
            &a0,
            &mut remote_calls,
            &mut management_routes,
            &writer_tx,
            &mut routes,
            &mut root_channels,
            &mut session_identity,
            &mut push_buffer,
            &mut live_roots,
            &mut pending_binds,
            &mut installed_route_epochs,
            &executor,
            &shutdown,
            &dispatch_path_metrics,
            lifecycle_probe.as_ref(),
            &shared_app.route_delivery_sessions,
        )
        .await
        {
            Ok(drained) => {
                if drained > 0 {
                    next_maintenance_at = tokio::time::Instant::now() + DRAIN_TICK_PERIOD;
                    health_rollup_worker.request_refresh();
                }
            }
            Err(error) => break Err(error),
        }

        if let Err(error) = candidate_requests
            .release(&a0, &routes, &management_routes, &dispatch_path_metrics)
            .await
        {
            break Err(error);
        }
        status_pushes.awaiting_binds(
            pending_binds
                .values()
                .filter(|pending| !pending.cancelled && !pending.deadline_reported)
                .map(|pending| pending.bind_root_id.clone()),
        );
        if tokio::time::Instant::now() >= next_drain_at {
            push::recover_reliable_ingress(
                &writer_tx,
                &dispatch_path_metrics,
                &executor,
                &routes,
                &root_channels,
                &session_identity,
                &mut retry_buffer,
                &mut push_buffer,
                &mut completed_tasks,
                &bg_sub_by_session,
                &mut bg_wake_pending,
                &mut bg_wake_epoch,
                lifecycle_probe.as_ref(),
            );
            dispatch_path_metrics.mark_frame_loop_step("push::emit_bg_event_wakes", "", 0);
            push::emit_bg_event_wakes(
                &writer_tx,
                &dispatch_path_metrics,
                &bg_subs,
                &mut bg_wake_pending,
            );
            dispatch_path_metrics.mark_frame_loop_step("warn_stuck_pending_watches", "", 0);
            dispatch_path_metrics.warn_stuck_pending_watches(&executor, &bg_sub_by_session);
            dispatch_path_metrics.mark_frame_loop_step("warn_slow_pending_binds", "", 0);
            warn_slow_pending_binds(&mut pending_binds, &executor);
            dispatch_path_metrics.mark_frame_loop_step("warn_slow_running_interactive_jobs", "", 0);
            warn_slow_running_interactive_jobs(&executor);
            dispatch_path_metrics.mark_frame_loop_step(
                "expire_overdue_route_binds",
                "route_bind",
                0,
            );
            if let Err(error) = expire_overdue_route_binds(
                &a0.writer,
                &a0,
                &executor,
                &mut pending_binds,
                &mut installed_route_epochs,
                &dispatch_path_metrics,
            )
            .await
            {
                break Err(error);
            }
            root_quiesce::settle_goodbye_quiesces(
                tokio::time::Instant::now(),
                false,
                &mut live_roots,
                &pending_binds,
                &mut root_channels,
                &executor,
            );

            dispatch_path_metrics.mark_frame_loop_step(
                "push::drain_retry_buffers_for_bound_routes",
                "",
                0,
            );
            let retried = push::drain_retry_buffers_for_bound_routes(
                &writer_tx,
                &dispatch_path_metrics,
                &routes,
                &mut retry_buffer,
            );
            dispatch_path_metrics.watch_delivery.kick();
            if retried > 0 {
                log::debug!(
                    "subc attach: retried {retried} reliable Push frame(s) after writer backpressure"
                );
            }

            step_order.send_keepalives(|frame| {
                matches!(
                    wire::try_enqueue_writer_frame(&writer_tx, &dispatch_path_metrics, frame),
                    wire::WriterEnqueueOutcome::Enqueued
                )
            });

            next_drain_at = tokio::time::Instant::now() + DRAIN_TICK_PERIOD;

            // Held bash calls the loop answers itself: ones whose client
            // cancelled them, and, once a drain's backstop is due, ones that
            // have not detached on their own.
            let bash_drain_due = drain_progress
                .as_ref()
                .is_some_and(|progress| Instant::now() >= progress.bash_backstop_at);
            dispatch_path_metrics.mark_frame_loop_step(
                "bash::answer_held_bash_calls_from_module_loop",
                "",
                0,
            );
            if let Err(error) = bash::answer_held_bash_calls_from_module_loop(
                &writer_tx,
                &routes,
                &dispatch_path_metrics,
                bash_drain_due,
            )
            .await
            {
                break Err(error);
            }

            if let Some(progress) = drain_progress.as_mut() {
                dispatch_path_metrics.mark_frame_loop_step("drain::held_request_census", "", 0);
                if !progress.quiesced_reported || !progress.deadline_reported {
                    let census = drain::held_request_census(
                        &active_tool_calls,
                        &pending_responses,
                        &dispatch_path_metrics,
                        &pending_bash_asks,
                        &bg_subs,
                        &pending_binds,
                        control_replies.len(),
                        &database_waits,
                        &ledger_edge,
                    );
                    if !progress.quiesced_reported && census.total() == 0 {
                        progress.quiesced_reported = true;
                        drain::report_drain_census(
                            drain::DRAIN_PHASE_QUIESCED,
                            &census,
                            lifecycle_probe.as_ref(),
                        );
                    }
                    if !progress.deadline_reported && Instant::now() >= progress.until {
                        progress.deadline_reported = true;
                        drain::report_drain_census(
                            drain::DRAIN_PHASE_DEADLINE,
                            &census,
                            lifecycle_probe.as_ref(),
                        );
                    }
                }
            }
        }

        // Merge queued and overflow updates before retrying pending status.
        // A slow writer must get the newest state, not an older pending copy
        // followed by the update that was already waiting in the channel.
        dispatch_path_metrics.mark_frame_loop_step("push::drain_lossy_push_batch", "", 0);
        let batch = push::drain_lossy_push_batch(&mut lossy_rx, &lossy_overflow);
        if !batch.is_empty() {
            dispatch_path_metrics.mark_frame_loop_step("push::drain_reliable_push_turn", "", 0);
            let (processed, deferred) = push::drain_reliable_push_turn(
                &writer_tx,
                &dispatch_path_metrics,
                &routes,
                &root_channels,
                &session_identity,
                &mut retry_buffer,
                &mut push_buffer,
                &mut completed_tasks,
                &bg_sub_by_session,
                &mut bg_wake_pending,
                &mut bg_wake_epoch,
                &mut reliable_rx,
                None,
                lifecycle_probe.as_ref(),
            );
            if let Some(probe) = lifecycle_probe.as_ref() {
                probe.reliable_push_batch_drained(processed);
            }
            if deferred {
                tokio::task::yield_now().await;
            }

            dispatch_path_metrics.mark_frame_loop_step(
                "push::process_lossy_push_envelope_batch",
                "",
                0,
            );
            push::process_lossy_push_envelope_batch(
                &writer_tx,
                &dispatch_path_metrics,
                &routes,
                &root_channels,
                &completed_tasks,
                batch,
                &mut status_pushes,
            );
        }

        dispatch_path_metrics.mark_frame_loop_step("StatusPushes::drain_turn", "", 0);
        status_pushes.drain_turn(&writer_tx, &dispatch_path_metrics, &routes, &root_channels);

        // The drain-tick arm below guarantees this select returns by
        // `next_drain_at`; publishing that promise lets the stall watchdog tell
        // an idle-but-ticking loop from one that stopped taking turns.
        dispatch_path_metrics.mark_frame_loop_step("ScopeDescribes::routes", "", 0);
        scope_describes.routes(&routes);
        dispatch_path_metrics.publish_frame_loop_wake_deadline(
            next_drain_at.saturating_duration_since(tokio::time::Instant::now()),
        );
        tokio::select! {
            biased;
            Some(ended) = scopes_ended_rx.recv() => {
                crate::local_secret::authorization::revoke(&ended.stamp);
                dispatch_path_metrics.mark_frame_loop_step("run_scopes::revoke", "", 0);
                run_scopes.revoke(&ended.stamp);
                session_identity.end_scope(&ended.stamp, &mut push_buffer, &dispatch_path_metrics);
                ledger_edge.scope_ended(&ended.keys);
                for frame in step_order.end_scope(&ended.stamp) {
                    if let Err(error) = send_reliable_writer_frame(&writer_tx, &dispatch_path_metrics, frame, "scope-ended step call").await {
                        break 'module_loop Err(error);
                    }
                }
                let keys: Vec<_> = pending_bash_asks.iter().filter(|(_, pending)| {
                    pending.cancel.scope.as_ref().is_some_and(|stamp| scope_describe::stamp_key(stamp) == scope_describe::stamp_key(&ended.stamp))
                        && pending.call_key.as_ref().is_some_and(|key| ended.keys.iter().any(|ended| &ended.call_key == key))
                }).map(|(key, _)| *key).collect();
                for key in keys {
                    if let Some(pending) = pending_bash_asks.remove(&key) {
                        if let Err(error) = end_withdrawn_bash_ask(&writer_tx, &ledger_edge, pending,
                            &routes, &mut live_roots, &mut route_bash_cancels, &shutdown, &dispatch_path_metrics).await {
                            break 'module_loop Err(error);
                        }
                    }
                }
            }
            Some(completion) = async {
                tokio::select! { biased;
                    completion = control_completion_rx.recv() => completion,
                    completion = configure_completion_rx.recv() => completion,
                }
            } => {
                dispatch_path_metrics.mark_frame_loop_step("process_route_bind_completion", "route_bind", completion.corr());
                if let Err(error) = process_route_bind_completion(
                    &writer_tx,
                    completion,
                    &a0,
                    |identity| remote_calls.enroll(identity),
                    &mut management_routes,
                    &mut routes,
                    &mut root_channels,
                    &mut session_identity,
                    &mut push_buffer,
                    &mut live_roots,
                    &mut pending_binds,
                    &mut installed_route_epochs,
                    &executor,
                    &shutdown,
                    &dispatch_path_metrics,
                    lifecycle_probe.as_ref(),
                    &shared_app.route_delivery_sessions,
                )
                .await
                {
                    break Err(error);
                }
                if let Err(error) = candidate_requests.release(&a0, &routes, &management_routes, &dispatch_path_metrics).await {
                    break Err(error);
                }
                next_maintenance_at = tokio::time::Instant::now() + DRAIN_TICK_PERIOD;
                health_rollup_worker.request_refresh();
            }
            event = remote_calls.next() => remote_calls.advance(event, &root_channels, &routes),
            Some(query) = worker_read_scopes.recv() => {
                dispatch_path_metrics.mark_frame_loop_step("gh_relay_route_scopes", "", 0);
                let scopes = gh_shim_session::route_scopes(&routes, &speech, storage_dir);
                let _ = query.reply.send(scopes.for_session(&query.session).cloned());
            }
            _ = shutdown.notified() => {
                dispatch_path_metrics.mark_frame_loop_step("run_module_loop/shutdown", "", 0);
                log_fatal_executor_response();
                break Ok(ModuleLoopExit::SkipSearchFlush);
            }
            error = pending_responses.replies.failed() => break Err(error),
            (maybe_frame, database_waited, ledger_waited, project_view, step_resume) = async {
                if let Some(frame) = candidate_requests.next_ready() {
                    return (Some(Ok(frame)), false, false, None, None);
                }
                tokio::select! {
                    frame = reader_rx.recv() => (frame, false, false, None, None),
                    frame = run_scopes.next_ready(&mut run_ready_rx) => (frame.map(Ok), false, false, None, None),
                    ready = database_waits.next_with_step(), if !database_waits.is_empty() => (Some(Ok(ready.frame)), true, ready.ledger_waited, None, ready.step_resume),
                    frame = ledger_ready_rx.recv() => (frame.map(Ok), true, true, None, None),
                    (frame, view) = settings_waits.next(), if settings_waits.waiting() => (Some(Ok(frame)), false, false, Some(view), None),
                    ready = step_order.next_dispatch() => (Some(Ok(ready.frame)), false, false, None, Some(ready.resume)),
                }
            } => {
                let frame = match maybe_frame {
                    None => {
                        log_connection_ended_without_goodbye();
                        crate::local_secret::authorization::runtime_ended();
                        break Ok(ModuleLoopExit::ConnectionLost);
                    }
                    Some(Err(error)) => break Err(error),
                    Some(Ok(frame)) => frame,
                };
                if let Some(session) = session.as_ref() {
                    match session.intercept(&frame.frame, &writer_tx, &dispatch_path_metrics).await {
                        Ok(true) => continue,
                        Ok(false) => {},
                        Err(error) => break Err(error),
                    }
                }
                dispatch_path_metrics.mark_frame_loop_frame(&frame.frame);
                #[cfg(test)]
                if let Some(hooks) = watchdog_test.as_ref() {
                    (hooks.before_frame)();
                }

                let frame = match candidate_requests.intercept(frame, &a0, &mut pending_binds, &executor, &dispatch_path_metrics).await {
                    Ok(Some(frame)) => frame,
                    Ok(None) => continue,
                    Err(error) => break Err(error),
                };
                let frame = if let (Some(session), None) = (session.as_deref(), &project_view) {
                    match settings_waits.defer(frame, session, &control, &executor, &a0.writer, &dispatch_path_metrics).await {
                        Ok(Some(frame)) => frame,
                        Ok(None) => continue,
                        Err(error) => break Err(error),
                    }
                } else { frame };

                if frame.frame.header.ty == FrameType::Goodbye {
                    settings_waits.cancel(route_key(frame.frame.header.channel, frame.frame.header.epoch));
                }

                let frame_route = route_key(frame.frame.header.channel, frame.frame.header.epoch);
                let custody_handoff = if ledger_waited && !routes.contains_key(&frame_route) {
                    ledger_edge.custody_handoff(frame_route, frame.frame.header.corr)
                } else {
                    None
                };
                let custody_approval = ledger_waited
                    && matches!(frame.frame.header.ty, FrameType::Response | FrameType::Error)
                    && pending_bash_asks.get(&ReverseCorrKey {
                        route: frame_route, corr: frame.frame.header.corr,
                    }).is_some_and(|ask| ask.custody_identity.is_some());
                if custody_handoff.is_none() && !custody_approval && !(ledger_waited && ledger_edge.is_withdrawn(&frame.frame)) && !ingress_route_should_be_processed(
                    &installed_route_epochs,
                    &reclaimed_routes,
                    &frame.frame,
                ) {
                    log::debug!(
                        "subc attach: silently dropping {:?} for uninstalled route {}@{}",
                        frame.frame.header.ty,
                        frame.frame.header.channel,
                        frame.frame.header.epoch
                    );
                    continue;
                }

                if step_resume.is_none() && !database_waited && !ledger_waited && frame.frame.header.ty == FrameType::Request && frame.frame.header.channel != 0 {
                    ledger_edge.log_received(&frame, &routes);
                    dispatch_path_metrics.tool_received_decoded(&frame);
                }
                let DecodedFrame { frame, phase_trace, parsed_body, confinement, launch_restore, codemode_policies } = frame;

                match frame.header.ty {
                    FrameType::Ping if frame.header.channel == 0 => {
                        dispatch_path_metrics.mark_frame_loop_wait("writer_queue/Pong", None);
                        let pong = match Frame::build_with_version(
                            frame.header.ver,
                            FrameType::Pong,
                            frame.header.flags,
                            0,
                            0,
                            frame.header.corr,
                            Vec::new(),
                        ) {
                            Ok(pong) => pong,
                            Err(error) => break Err(SubcError::FrameBuild(error)),
                        };
                        if let Err(error) = send_reliable_writer_frame(&pong_tx, &dispatch_path_metrics, pong, "Pong control reply").await {
                            break Err(error);
                        }
                    }
                    FrameType::Goodbye if frame.header.channel == 0 => {
                        log_daemon_goodbye();
                        crate::local_secret::authorization::runtime_ended();
                        break Ok(ModuleLoopExit::Graceful);
                    }
                    FrameType::Goodbye => {
                        let channel = route_key(frame.header.channel, frame.header.epoch);
                        a0.cancel(channel);
                        if let Some(stamp) = routes.get(&channel).filter(|identity| !flow_read::is_head_read_route(identity)).and_then(|identity| identity.scope.clone()) {
                            scope_describes.goodbye(stamp);
                        }
                        if let Err(error) = teardown_installed_route(
                            &writer_tx,
                            Some(&ledger_edge),
                            Some(&run_scopes),
                            &dispatch_path_metrics,
                            &executor,
                            channel,
                            "Goodbye",
                            drain_progress.is_none(),
                            None,
                            &mut installed_route_epochs,
                            &mut routes,
                            &mut management_routes,
                            &mut root_channels,
                            &mut bg_subs,
                            &mut bg_sub_by_session,
                            &mut bg_wake_pending,
                            &mut pending_bash_asks,
                            &mut live_roots,
                            &mut route_bash_cancels,
                            &active_tool_calls,
                            &mut pending_responses,
                            &mut pending_binds,
                            &mut retry_buffer,
                            &mut push_buffer,
                            &mut session_identity,
                            &shutdown,
                            tool_response_body_limit,
                            lifecycle_probe.as_ref(),
                            &shared_app.route_delivery_sessions,
                        )
                        .await
                        {
                            break Err(error);
                        }
                    }
                    FrameType::Response | FrameType::Error if frame.header.channel != 0 => {
                        if standalone::reply(&writer_tx, &frame) {
                            continue;
                        }
                        let decoded = DecodedFrame {frame, phase_trace, parsed_body, confinement, launch_restore, codemode_policies};
                        let decoded = if !ledger_waited {
                            match ledger_edge.authorize(decoded, &pending_bash_asks, &executor) {
                                Ok(()) => continue,
                                Err(decoded) => decoded,
                            }
                        } else {decoded};
                        let frame = decoded.frame;
                        if let Err(error) = handle_bash_elicitation_reply(
                            &writer_tx,
                             &frame,
                             ledger_waited && frame.header.ty == FrameType::Error,
                             &mut pending_bash_asks,
                            &routes,
                            &mut live_roots,
                            &executor,
                            &shutdown,
                            &bash_deferred_tx,
                            &bash_poll_touch_tx,
                            &dispatch_path_metrics,
                            &mut route_bash_cancels,
                            dispatch,
                        )
                        .await
                        {
                            break Err(error);
                        }
                    }
                    FrameType::Response | FrameType::Error | FrameType::StreamData | FrameType::StreamEnd if frame.header.channel == 0 => {
                        // Replies to AFT's own channel-0 requests (readiness).
                        let corr = frame.header.corr;
                        let ty = frame.header.ty;
                        if !control_replies.resolve(frame) {
                            log::debug!(
                                "subc attach: dropping unmatched channel-0 {ty:?} for corr {corr}"
                            );
                        }
                    }
                    FrameType::Request if frame.header.channel == 0 => {
                        // Keep the control future on the heap so it does not enlarge
                        // the loop's poll stack frame, including for tool requests.
                        if let Err(error) = heap_module_future(|| handle_control_request(
                            &a0.writer,
                            &writer_tx,
                            &a0,
                            Some(&ledger_edge),
                            &frame,
                            &shared_app,
                            &executor,
                            &standing_actor,
                            &mut live_roots,
                            &mut pending_binds,
                            &mut installed_route_epochs,
                            &mut routes,
                            &mut management_routes,
                            &mut root_channels,
                            &mut bg_subs,
                            &mut bg_sub_by_session,
                            &mut bg_wake_pending,
                            &mut pending_bash_asks,
                            &mut route_bash_cancels,
                            &active_tool_calls,
                            &mut pending_responses,
                            &mut retry_buffer,
                            &mut push_buffer,
                            &mut session_identity,
                            &shutdown,
                            &configure_completion_tx,
                            &dispatch_path_metrics,
                            lifecycle_probe.as_ref(),
                            &health_rollup_cache,
                            &push_senders,
                            dispatch,
                            user_config_path.as_deref(),
                            session.as_deref().map(|session| (session, project_view)),
                            tool_response_body_limit,
                            Some(&run_scopes),
                            storage_dir,
                        ))
                        .await
                        {
                            break Err(error);
                        }
                    }
                    FrameType::Request => {
                        let route = route_key(frame.header.channel, frame.header.epoch);
                        let corr = frame.header.corr;
                        if step_resume.is_some() {
                            dispatch_path_metrics.tool_waits_for_step(route, corr, false);
                        }
                        let decoded = DecodedFrame { frame, phase_trace, parsed_body, confinement, launch_restore, codemode_policies };
                        let decoded = if step_resume.is_some() || ledger_waited || database_waited {
                            decoded
                        } else {
                            match step_order.admit(decoded, routes.get(&route)) {
                                step_order::Admission::Ready(decoded) => decoded,
                                step_order::Admission::Wait => {
                                    dispatch_path_metrics.tool_waits_for_step(route, corr, true);
                                    continue;
                                }
                                step_order::Admission::Invalid(decoded, error) => {
                                    if let Err(error) = send_provider_error(&writer_tx, &dispatch_path_metrics, &decoded.frame, error).await {
                                        break Err(error);
                                    }
                                    continue;
                                }
                            }
                        };
                        // A head-stamped route carried by Basal may only make exact file
                        // reads, so it goes to the read handler and never reaches the
                        // handlers below that bypass tool dispatch.
                        if let Some(identity) = routes.get(&route).filter(|identity| flow_read::is_head_read_route(identity)) {
                            if let Err(error) = flow_read::dispatch_head_read_route(&writer_tx, &dispatch_path_metrics, &decoded, identity, &routes, &executor, &active_tool_calls, Some(&control)).await {
                                break Err(error);
                            }
                            continue;
                        }
                        if let Ok(body) = decoded.body() {
                            if stop_session::is_request(body) {
                                let key = routes.get(&route)
                                    .filter(|identity| identity.role == tool_provider::RouteRole::ToolProviderV1)
                                    .and_then(stop_session::key_for_route)
                                    .or_else(|| management_routes.get(&route).and_then(|identity| identity.stop_session.clone()));
                                match session_stops.begin(body, key, |key| database_waits.can_fence_owner(key) && dispatch_path_metrics.watch_yields.can_fence_owner(key)) {
                                     Ok(start) => {
                                         let mut batch = stop_session::StopBatch::new();
                                         if let Some(key) = start.session_key() {
                                             database_waits.fence_owner(key, decoded.phase_trace.arrival_order(), step_order.oldest_unresolved_owner());
                                             batch.items = remote_calls.stop_session(key);
                                             if let Err(error) = stop_session::stop_calls(key, &mut batch, &writer_tx, &dispatch_path_metrics,
                                                 &routes, &executor, &active_tool_calls, &pending_responses, &ledger_edge,
                                                 &mut database_waits, &run_scopes, &mut pending_bash_asks,
                                                 &mut live_roots, &mut route_bash_cancels) {
                                                 break Err(error);
                                             }
                                         }
                                         stop_session::spawn(&writer_tx, &dispatch_path_metrics, &decoded.frame, &executor, storage_dir, start, batch);
                                     }
                                     Err(refusal) => {
                                         stop_session::spawn_refusal(&writer_tx, &dispatch_path_metrics, &decoded.frame, refusal);
                                     }
                                }
                                continue;
                            }
                        }
                        if let Some(identity @ ManagementIdentity { admission: ManagementAdmission::RemoteTools(binding), .. }) = management_routes.get(&route) {
                            let body = decoded.body().ok().cloned();
                            remote_calls.request(decoded.frame, body, identity, binding);
                            continue;
                        }
                        if let Ok(body) = decoded.body() {
                            if body.get("name").or_else(|| body.get("op")).and_then(Value::as_str)
                                == Some(cortexkit_role_tool_display::DISPLAY_READ) {
                                if let Some(identity) = management_routes.get(&route) {
                                    if let Err(error) = admit_management_flow_request(identity, Some(body)) {
                                        log_management_refusal(identity, &decoded.frame, &error);
                                        if let Err(error) = send_provider_error(&writer_tx, &dispatch_path_metrics, &decoded.frame, error).await {
                                            break Err(error);
                                        }
                                        continue;
                                    }
                                }
                                let principal = management_routes.get(&route)
                                    .filter(|identity| !matches!(identity.admission, ManagementAdmission::ProjectFree { .. }))
                                    .and_then(|identity| identity.principal.clone());
                                dispatch_display_read(&writer_tx, &dispatch_path_metrics, &decoded.frame, principal, body);
                                continue;
                            }
                        }
                        // Flow routes keep their operation allowlist refusal even
                        // when an operation has a separate operator-only gate.
                        if let Some(identity) = management_routes.get(&route) {
                            if identity.admission == ManagementAdmission::FlowOnly {
                                if let Err(error) = admit_management_flow_request(identity, decoded.body().ok()) {
                                    log_management_refusal(identity, &decoded.frame, &error);
                                    if let Err(error) = send_provider_error(&writer_tx, &dispatch_path_metrics, &decoded.frame, error).await {
                                        break Err(error);
                                    }
                                    continue;
                                }
                            }
                        }
                        if let Ok(body) = decoded.body() {
                            if let Some(op) = folder_git::operation(body) {
                                let result = if let Some(identity) = management_routes.get(&route) {
                                    folder_git_service.dispatch(&writer_tx, &dispatch_path_metrics, &decoded.frame, identity, op, body).await
                                } else {
                                    send_provider_error(&writer_tx, &dispatch_path_metrics, &decoded.frame, folder_git::operator_required()).await
                                };
                                if let Err(error) = result { break Err(error); }
                                continue;
                            }
                            if shells::is_request(body) {
                                let result = if let Some(identity) = management_routes.get(&route) {
                                    shells_service.dispatch(&writer_tx, &dispatch_path_metrics, &decoded.frame, identity, body).await
                                } else {
                                    send_provider_error(&writer_tx, &dispatch_path_metrics, &decoded.frame, shells::operator_refusal(body)).await
                                };
                                if let Err(error) = result { break Err(error); }
                                continue;
                            }
                        }
                        // Bind admission, not request-supplied scope data, limits
                        // flow management routes to the manifest's flow operations
                        // before any store, provider, or general tool dispatch.
                        // Tool routes retain their separate call-mode contract.
                        if let Some(identity) = management_routes.get(&route) {
                            if let Err(error) = admit_management_flow_request(identity, decoded.body().ok()) {
                                log_management_refusal(identity, &decoded.frame, &error);
                                if let Err(error) = send_provider_error(&writer_tx, &dispatch_path_metrics, &decoded.frame, error).await {
                                    break Err(error);
                                }
                                continue;
                            }
                            if matches!(&identity.admission, ManagementAdmission::ProjectFree { .. } | ManagementAdmission::Occipital) {
                                if let Err(error) = handle_metadata_route_request(&writer_tx, &decoded.frame, &dispatch_path_metrics, identity, &shared_app, storage_dir).await {
                                    break Err(error);
                                }
                                continue;
                            }
                        }
                        if let (Some(identity), Ok(body)) = (routes.get(&route), decoded.body()) {
                            if diagnostics_findings::is_request(body) {
                                if let Err(error) = diagnostics_findings::dispatch(
                                    &writer_tx, &dispatch_path_metrics, &decoded.frame,
                                    identity.scope.as_ref(), body, &health_rollup_cache, &executor,
                                ).await {
                                    break Err(error);
                                }
                                continue;
                            }
                            if let Some(error) = occipital_session_refusal(identity, body) {
                                if let Err(error) = send_provider_error(&writer_tx, &dispatch_path_metrics, &decoded.frame, error).await {
                                    break Err(error);
                                }
                                continue;
                            }
                            if let Err(error) = carrier_read_only::admit(identity, body) {
                                if let Err(error) = send_provider_error(&writer_tx, &dispatch_path_metrics, &decoded.frame, error).await {
                                    break Err(error);
                                }
                                continue;
                            }
                        }
                        if let (Some(identity), Ok(body)) = (management_routes.get(&route), decoded.body()) {
                            if diagnostics_findings::is_request(body) {
                                if let Err(error) = diagnostics_findings::dispatch(
                                    &writer_tx, &dispatch_path_metrics, &decoded.frame,
                                    identity.scope.as_ref(), body, &health_rollup_cache, &executor,
                                ).await {
                                    break Err(error);
                                }
                                continue;
                            }
                            if permissions::is_request(body) {
                                permissions::spawn_request(
                                    &writer_tx, &dispatch_path_metrics, &decoded.frame,
                                    identity, body, &shared_app, &executor, &remote_calls.bash,
                                    &control, &management_waits, drain_progress.is_some(),
                                );
                                continue;
                            }
                            if shell_scan::is_request(body) {
                                let settings = shell_scan::SettingsSource::new(session.as_deref(), user_config_path.as_deref(), identity.scope.as_ref());
                                shell_scan::spawn(&writer_tx, &dispatch_path_metrics, &decoded.frame, identity, body, &executor, settings, storage_dir);
                                continue;
                            }
                        }
                        // Record the received key before admission can wait, so a
                        // tool.yield on the same route can find the waiting call.
                        ledger_edge.note_received(&decoded, &routes);
                        // A codemode program's tool call runs with its owner route's
                        // access (the head agent's, or a worker run's own worker's):
                        // every step below sees the owner-derived identity.
                        let codemode_routes;
                        if let Some(run) = routes.get(&route) {
                            run_scopes.note_call(run, &decoded);
                        }
                        let (mut decoded, routes_for_call, codemode_call) = if let Some(identity) = custody_handoff {
                            // Admission and authority already came from the live route.
                            codemode_routes = codemode::overlay(&routes, route, identity);
                            (decoded, &codemode_routes, false)
                        } else { match codemode_owners::admit_frame(&routes, route, decoded, ledger_waited, &mut database_waits, &executor) {
                            codemode_owners::FrameAdmission::Ready(decoded, None) => (decoded, &routes, false),
                            codemode_owners::FrameAdmission::Ready(decoded, Some(effective)) => {
                                codemode_routes = codemode::overlay(&routes, route, effective);
                                (decoded, &codemode_routes, true)
                            }
                            codemode_owners::FrameAdmission::Deferred => continue,
                            codemode_owners::FrameAdmission::Refused(decoded, error) => {
                                if ledger_waited {
                                    match ledger_edge.take_admitted(&decoded.frame, true, &writer_tx, &dispatch_path_metrics).await {
                                        Ok(true) => {}
                                        Ok(false) => continue,
                                        Err(error) => break Err(error),
                                    }
                                }
                                if let Some(run) = routes.get(&route) {
                                    note_route_tool_call(run, &dispatch_path_metrics);
                                }
                                if let Err(error) = send_provider_error(&writer_tx, &dispatch_path_metrics, &decoded.frame, error).await {
                                    break Err(error);
                                }
                                continue;
                            }
                        }};
                        decoded.phase_trace.set_stop_owner(routes_for_call.get(&route).and_then(stop_session::key_for_route));
                        // The run route's own health counter notes its calls; the
                        // head-derived identity does not count them again.
                        if let Some(run) = routes.get(&route).filter(|_| codemode_call) {
                            note_route_tool_call(run, &dispatch_path_metrics);
                        }
                        // A recorded call already passed this step; only the end of its
                        // run while it was being recorded can still refuse it.
                        if let Some(error) = routes_for_call.get(&route).filter(|_| ledger_waited).and_then(|identity| run_scopes.ended_refusal(identity)) {
                            match ledger_edge.take_admitted(&decoded.frame, routes.contains_key(&route), &writer_tx, &dispatch_path_metrics).await {
                                Ok(true) => {}
                                Ok(false) => continue,
                                Err(error) => break Err(error),
                            }
                            if let Err(error) = send_provider_error(&writer_tx, &dispatch_path_metrics, &decoded.frame, error).await {
                                break Err(error);
                            }
                            continue;
                        }
                        let decoded = if let Some(identity) = routes_for_call.get(&route).filter(|_| !ledger_waited) {
                            match run_scopes.defer(decoded, identity, &run_ready_tx) {
                                Ok(()) => continue,
                                Err(decoded) => decoded,
                            }
                        } else { decoded };
                        let decoded = if !database_waited && !management_routes.contains_key(&route) && !tool_provider::keyed_route_frame(&decoded, routes_for_call) {
                            match database_waits.defer(decoded, routes_for_call, &executor) {
                                Ok(()) => continue,
                                Err(decoded) => decoded,
                            }
                        } else {
                            decoded
                        };
                        // A scoped worker's saved confinement is read from aft.db on
                        // a blocking thread, never here; the call comes back carrying
                        // it, then passes the ledger and admission. Calls the ledger
                        // hands back already went through this step.
                        let decoded = if !ledger_waited && !management_routes.contains_key(&route) {
                            match database_waits.read_confinement(decoded, routes_for_call, &executor) {
                                Ok(()) => continue,
                                Err(decoded) => decoded,
                            }
                        } else {
                            decoded
                        };
                        let decoded = if !ledger_waited && !management_routes.contains_key(&route) {
                            match database_waits.restore_launch(decoded, routes_for_call, &executor) {
                                Ok(()) => continue,
                                Err(decoded) => decoded,
                            }
                        } else { decoded };
                        // Unrestored grants do not block unrelated tools or shells.
                        // Path checks refuse grant-dependent access; shells disclose
                        // the missing grants and use only currently effective authority.
                        let decoded = if !ledger_waited && !management_routes.contains_key(&route) {
                            match ledger_edge.defer_after_step(decoded, routes_for_call, &executor, &writer_tx, &dispatch_path_metrics, tool_provider::LedgerPrerequisites {
                                step_resume,
                                database_waits: Some(&mut database_waits),
                            }) {
                                Ok(()) => {
                                    if step_order.owns((route, corr)) {
                                        dispatch_path_metrics.tool_waits_for_step(route, corr, true);
                                    }
                                    continue;
                                }
                                Err(decoded) => decoded,
                            }
                        } else {decoded};
                        // The recorded call may have outlived its confinement read.
                        // A withdrawn call has its answer and needs no new read.
                        let refresh = if ledger_waited && !ledger_edge.is_withdrawn(&decoded.frame) {
                            routes_for_call.get(&route).zip(ledger_edge.waiting_cancel_signal(&decoded.frame))
                        } else { None };
                        let decoded = if let Some((identity, cancel)) = refresh {
                            match database_waits.refresh_ledger_confinement(decoded, identity, &executor, cancel) {
                                Ok(()) => continue,
                                Err(decoded) => decoded,
                            }
                        } else { decoded };
                        let parsed_body = decoded.parsed_body.into_inner();
                        let confinement = decoded.confinement;
                        let frame = decoded.frame;
                        let phase_trace = decoded.phase_trace;
                        if ledger_waited {
                            match ledger_edge.take_admitted(&frame, routes.contains_key(&route), &writer_tx, &dispatch_path_metrics).await {
                                Ok(true) => {}
                                Ok(false) => continue,
                                Err(error) => break Err(error),
                            }
                        }
                        let result = if management_routes.contains_key(&route)
                            && gh_relay_operation(&frame).is_some()
                        {
                            // Management routes bind only for first-party principals
                            // (CortexKit modules and harnesses AFT trusts; see
                            // route_bind), and routes limited to some operations were
                            // refused above, so this caller may use the GitHub relay.
                            spawn_gh_relay(
                                &writer_tx,
                                &frame,
                                &gh_relay,
                                &dispatch_path_metrics,
                                true,
                                gh_shim_session::route_scopes(&routes, &speech, storage_dir),
                                &management_waits,
                                module_drain.is_active(),
                            );
                            Ok(())
                        } else if management_routes.contains_key(&route) {
                            handle_management_request(
                                &a0.writer,
                                &frame,
                                &shared_app,
                                &executor,
                                &live_roots,
                                &root_channels,
                                &routes,
                                &active_tool_calls,
                                &health_rollup_cache,
                                &dispatch_path_metrics,
                                management_routes.get(&route).and_then(|identity| identity.principal.as_ref()),
                                storage_dir,
                            )
                            .await
                        } else {
                            // Keep construction of the large tool-call future out
                            // of the loop's poll stack as well as its stored state.
                            heap_module_future(|| handle_tool_call_with_capabilities(
                                &writer_tx,
                                &frame,
                                parsed_body,
                                confinement,
                                phase_trace,
                                routes_for_call,
                                &pending_binds,
                                &reclaimed_routes,
                                &mut live_roots,
                                &executor,
                                &active_tool_calls,
                                &pending_deferred_setups,
                                &shutdown,
                                &connection_cancel,
                                &bash_deferred_tx,
                                &bash_poll_touch_tx,
                                &dispatch_path_metrics,
                                &mut route_bash_cancels,
                                &mut pending_bash_asks,
                                &mut next_bash_ask_corr,
                                &mut bg_subs,
                                &mut bg_sub_by_session,
                                &mut bg_wake_pending,
                                &mut bg_wake_epoch,
                                dispatch,
                                &deferred_response_tx,
                                allow_native_passthrough,
                                tool_response_body_limit,
                                &module_drain,
                                Some(&control),
                                rich_ui_proofs,
                            ))
                            .await
                        };
                        if let Err(error) = result {
                            break Err(error);
                        }
                    }
                    FrameType::Cancel if ledger_waited => {
                        // Only the ledger edge sends this: tool.withdraw settled
                        // a held call before it dispatched. Withdraw its pending
                        // question and end its request with `not_started`.
                        let route = route_key(frame.header.channel, frame.header.epoch);
                        let corr = frame.header.corr;
                        if frame.body == consent::person_stop::PERSON_STOPPED.as_bytes() {
                            consent::person_stop::note_waiter(&executor, route, corr);
                        }
                        let ask = pending_bash_asks
                            .iter()
                            .find(|(_, ask)| ask.route == route && ask.tool_corr == corr)
                            .map(|(key, _)| *key)
                            .and_then(|key| pending_bash_asks.remove(&key));
                        let Some(pending) = ask else {
                            ledger_edge.mark_withdrawn(route, corr);
                            // The call may be waiting for a person's card in a
                            // task of its own. End that wait as a client's
                            // Cancel does, so that the card goes away and a
                            // late yes starts nothing.
                            let active = cancel_active_tool_call(
                                &active_tool_calls,
                                executor.as_ref(),
                                route,
                                corr,
                                "withdrawn while waiting",
                            );
                            dispatch_path_metrics
                                .held_bash_calls
                                .request_cancel(route, corr);
                            // A held shell reports its own completion after
                            // closing the card. Sending a terminal here too
                            // would race with that completion after a yes.
                            let Some(request) = active else {
                                continue;
                            };
                            if let Some(terminal) = ledger_edge.withdrawn_frame(
                                route,
                                corr,
                                request.ver,
                                request.flags,
                            ) {
                                let sent = match terminal.map_err(SubcError::FrameBuild) {
                                    Ok(terminal) => {
                                        send_reliable_writer_frame(
                                            &writer_tx,
                                            &dispatch_path_metrics,
                                            terminal,
                                            "withdrawn waiting call",
                                        )
                                        .await
                                    }
                                    Err(error) => Err(error),
                                };
                                if let Err(error) = sent {
                                    break Err(error);
                                }
                            }
                            continue;
                        };
                        if let Err(error) = end_withdrawn_bash_ask(
                            &writer_tx,
                            &ledger_edge,
                            pending,
                            &routes,
                            &mut live_roots,
                            &mut route_bash_cancels,
                            &shutdown,
                            &dispatch_path_metrics,
                        )
                        .await
                        {
                            break Err(error);
                        }
                    }
                    FrameType::Cancel => {
                        let channel = route_key(frame.header.channel, frame.header.epoch);
                        let corr = frame.header.corr;
                        if remote_calls.cancel(channel, corr) || shells_service.cancel(channel, corr).await || folder_git_service.cancel(channel, corr).await { continue; }
                        if management_waits.cancel(channel, corr) {
                            continue;
                        }
                        if ledger_edge.cancel(channel, corr) {
                            continue;
                        }
                        // The daemon frees a request's credit only on the
                        // module's terminal frame, never on the client's Cancel.
                        // A call this Cancel stops tracking will never answer
                        // on its own, so it is answered here.
                        let cancelled_native = cancel_active_tool_call(
                            &active_tool_calls,
                            executor.as_ref(),
                            channel,
                            corr,
                            "Cancel frame",
                        );
                        if cancelled_native.is_some() { step_order.handoff(channel, corr); }
                        let cancelled_call = cancelled_native.or_else(|| step_order.cancel(channel, corr)).or_else(|| database_waits.cancel(channel, corr)).or_else(|| run_scopes.cancel(channel, corr));
                        let cancelled_deferred = pending_responses.cancel_request(channel, corr);
                        if cancelled_call.is_some() || cancelled_deferred {
                            let request = cancelled_call.unwrap_or(RequestFrameMeta {
                                deadline: None,
                                ver: frame.header.ver,
                                flags: frame.header.flags,
                            });
                             let sent = match queued_call::cancelled_frame(channel, corr, request) {
                                Ok(error_frame) => {
                                    send_reliable_writer_frame(
                                        &writer_tx,
                                        &dispatch_path_metrics,
                                        error_frame,
                                        "cancelled tool call error",
                                    )
                                    .await
                                }
                                Err(error) => Err(error),
                            };
                            if let Err(error) = sent {
                                break Err(error);
                            }
                        }
                        if bg_subs.get(&channel).is_some_and(|sub| sub.corr == corr) {
                            if let Err(error) = end_bg_subscription(
                                &writer_tx,
                                &dispatch_path_metrics,
                                &mut bg_subs,
                                &mut bg_sub_by_session,
                                &mut bg_wake_pending,
                                channel,
                                routes.get(&channel),
                                "cancel",
                            )
                            .await
                            {
                                break Err(error);
                            }
                        }
                        if let Err(error) = cancel_pending_bash_ask_for_tool_call(
                            &writer_tx,
                            &mut pending_bash_asks,
                            channel,
                            frame.header.corr,
                            &routes,
                            &mut live_roots,
                            &mut route_bash_cancels,
                            &shutdown,
                            &dispatch_path_metrics,
                        )
                        .await
                        {
                            break Err(error);
                        }
                        // A held bash call never passes through the active
                        // tool calls above: its wait task holds it. The caller
                        // cancelled the request, so answer it now and release
                        // the daemon's credit. Server-completion calls stop
                        // their command; legacy waits hand it to the background.
                        if dispatch_path_metrics.held_bash_calls.request_cancel(channel, corr) {
                            if let Err(error) = bash::answer_held_bash_calls_from_module_loop(
                                &writer_tx,
                                &routes,
                                &dispatch_path_metrics,
                                false,
                            )
                            .await
                            {
                                break Err(error);
                            }
                        }
                    }
                    FrameType::Push if frame.header.channel == 0 => {
                        match drain::decode_notice(&frame.body) {
                            Some((reason, deadline_ms)) => {
                                let census = drain::held_request_census(
                                    &active_tool_calls,
                                    &pending_responses,
                                    &dispatch_path_metrics,
                                    &pending_bash_asks,
                                    &bg_subs,
                                    &pending_binds,
                                    control_replies.len(),
                        &database_waits,
                        &ledger_edge,
                                );
                                drain::report_drain_census(
                                    drain::DRAIN_PHASE_START,
                                    &census,
                                    lifecycle_probe.as_ref(),
                                );
                                let until = drain::draining_window_end(deadline_ms);
                                // Opening the window is what detaches foreground
                                // bash waits: each checks it on its next poll.
                                 scope_describe_task.abort();
                                 speech_runtime.handoff_startup();
                                  module_drain.begin(until);
                                  crate::semantic_index::cancel_onnx_runtime_install();
                                  crate::bash_background::registry::BgTaskRegistry::save_saved_task_scan(storage_dir);
                                  root_quiesce::settle_goodbye_quiesces(tokio::time::Instant::now(), true, &mut live_roots, &pending_binds, &mut root_channels, &executor);
                                 management_waits.drain();
                                drain_progress = Some(drain::DrainProgress {
                                    until,
                                    quiesced_reported: false,
                                    deadline_reported: false,
                                    bash_backstop_at: drain::bash_drain_backstop_at(
                                        Instant::now(),
                                        until,
                                    ),
                                });
                                 let admission_frames = match database_waits.drain_for_module_drain()
                                     .and_then(|mut frames| {
                                         frames.extend(ledger_edge.drain_for_module_drain(&writer_tx, &dispatch_path_metrics)?);
                                          frames.extend(run_scopes.drain()?);
                                          frames.extend(step_order.drain()?);
                                         Ok(frames)
                                     }) {
                                     Ok(frames) => frames,
                                     Err(error) => break Err(error),
                                 };
                                 let mut admission_error = None;
                                 for frame in admission_frames {
                                     if let Err(error) = send_reliable_writer_frame(&writer_tx, &dispatch_path_metrics, frame, "drained admission").await {
                                         admission_error = Some(error);
                                         break;
                                     }
                                 }
                                 if let Some(error) = admission_error { break Err(error); }
                                  shells_service.drain().await;
                                  folder_git_service.drain().await;
                                  let ended = match end_bg_subscriptions_for_drain(
                                    &writer_tx,
                                    &dispatch_path_metrics,
                                    &mut bg_subs,
                                    &mut bg_sub_by_session,
                                    &mut bg_wake_pending,
                                    &routes,
                                )
                                .await
                                {
                                    Ok(ended) => ended,
                                    Err(error) => break Err(error),
                                };
                                let asks = pending_bash_asks.len();
                                if let Err(error) = settle_pending_bash_asks_for_module_drain(
                                    &writer_tx,
                                    &mut pending_bash_asks,
                                    &routes,
                                    &mut live_roots,
                                    &mut route_bash_cancels,
                                    &shutdown,
                                    &dispatch_path_metrics,
                                )
                                .await
                                {
                                    break Err(error);
                                }
                                let deferred = match answer_deferred_responses_for_module_drain(
                                    &writer_tx,
                                    &mut pending_responses,
                                    &routes,
                                    &mut live_roots,
                                    executor.as_ref(),
                                    &active_tool_calls,
                                    &shutdown,
                                    &dispatch_path_metrics,
                                    tool_response_body_limit,
                                )
                                .await
                                {
                                    Ok(deferred) => deferred,
                                    Err(error) => break Err(error),
                                };
                                log::info!(
                                    "subc attach: module draining (reason={reason:?}); ended {ended} held bg_events stream(s), answered {asks} permission ask(s) and {deferred} deferred response(s), detaching foreground bash waits so the drain can quiesce"
                                );
                                let census = drain::held_request_census(
                                    &active_tool_calls,
                                    &pending_responses,
                                    &dispatch_path_metrics,
                                    &pending_bash_asks,
                                    &bg_subs,
                                    &pending_binds,
                                    control_replies.len(),
                        &database_waits,
                        &ledger_edge,
                                );
                                drain::report_drain_census(
                                    drain::DRAIN_PHASE_RELEASED,
                                    &census,
                                    lifecycle_probe.as_ref(),
                                );
                            }
                            None => {}
                        }
                    }
                    // Incoming push messages are ignored here. Cancel frames are
                    // handled above for active and deferred tool calls plus pending
                    // bash elicitation requests.
                    _ => {}
                }
            }
            Some(pending) = deferred_response_rx.recv() => {
                dispatch_path_metrics.mark_frame_loop_step("PendingSubcResponses::register", "", pending.corr);
                let route = pending.route;
                let route_ended =
                    !routes.contains_key(&route) && pending.custody_identity.is_none();
                if (!route_ended || pending.watch.is_some())
                    && active_tool_call_is_registered(
                        &active_tool_calls,
                        pending.route,
                        pending.corr,
                    )
                {
                    pending_responses.register(pending);
                    if route_ended {
                        // The route closed before this turn saw its watch.
                        pending_responses.end_route_watches(
                            route,
                            &active_tool_calls,
                            &dispatch_path_metrics,
                            Some(&ledger_edge),
                        );
                    }
                    // A deferred response that starts during a drain would hold
                    // it open for up to its own two-minute deadline.
                    if module_drain.is_active() {
                        if let Err(error) = answer_deferred_responses_for_module_drain(
                            &writer_tx,
                            &mut pending_responses,
                            &routes,
                            &mut live_roots,
                            executor.as_ref(),
                            &active_tool_calls,
                            &shutdown,
                            &dispatch_path_metrics,
                            tool_response_body_limit,
                        )
                        .await
                        {
                            break Err(error);
                        }
                    }
                } else {
                    if let Some(cancellation) = &pending.pending.cancellation {
                        cancellation.request_cancel();
                    }
                    finish_active_tool_call(&active_tool_calls, pending.route, pending.corr);
                }
            }
            Some((root_id, frame)) = reliable_rx.recv() => {
                dispatch_path_metrics.mark_frame_loop_step("push::drain_reliable_push_turn", "", 0);
                // Even a bounded FIFO burst must yield to RouteBind completions.
                let (processed, deferred) = push::drain_reliable_push_turn(
                    &writer_tx,
                    &dispatch_path_metrics,
                    &routes,
                    &root_channels,
                    &session_identity,
                    &mut retry_buffer,
                    &mut push_buffer,
                    &mut completed_tasks,
                    &bg_sub_by_session,
                    &mut bg_wake_pending,
                    &mut bg_wake_epoch,
                    &mut reliable_rx,
                    Some((root_id, frame)),
                    lifecycle_probe.as_ref(),
                );
                if let Some(probe) = lifecycle_probe.as_ref() {
                    probe.reliable_push_batch_drained(processed);
                }
                if deferred {
                    tokio::task::yield_now().await;
                }
            }
            Some((order, root_id, frame)) = lossy_rx.recv() => {
                dispatch_path_metrics.mark_frame_loop_step("push::process_lossy_push_envelope_batch", "", 0);
                // When both push lanes have work, handle a small reliable slice before lossy work.
                // That ordering lets completed task ids suppress stale BashLongRunning frames.
                // The slice stays bounded so reliable bursts cannot monopolize this loop turn.
                let (processed, deferred) = push::drain_reliable_push_turn(
                    &writer_tx,
                    &dispatch_path_metrics,
                    &routes,
                    &root_channels,
                    &session_identity,
                    &mut retry_buffer,
                    &mut push_buffer,
                    &mut completed_tasks,
                    &bg_sub_by_session,
                    &mut bg_wake_pending,
                    &mut bg_wake_epoch,
                    &mut reliable_rx,
                    None,
                    lifecycle_probe.as_ref(),
                );
                if let Some(probe) = lifecycle_probe.as_ref() {
                    probe.reliable_push_batch_drained(processed);
                }
                if deferred {
                    tokio::task::yield_now().await;
                }

                // Drain the currently queued burst in one loop turn so lossy
                // status/progress updates can be merged before reaching subc's
                // shared egress queue. Each lossy frame gets a sequence number
                // before it goes to the channel or overflow buffer, so the
                // combined batch is sorted back into producer order before
                // coalescing drops stale updates for the same key.
                let mut batch = vec![(order, root_id, frame)];
                batch.extend(push::drain_lossy_push_batch(&mut lossy_rx, &lossy_overflow));
                push::process_lossy_push_envelope_batch(
                    &writer_tx,
                    &dispatch_path_metrics,
                    &routes,
                    &root_channels,
                    &completed_tasks,
                    batch,
                    &mut status_pushes,
                );
            }
            Some(done) = bash_deferred_rx.recv() => {
                dispatch_path_metrics.mark_frame_loop_step("bash::handle_bash_deferred_completion", "", 0);
                decrement_counted_channel(&dispatch_path_metrics.bash_deferred_queued);
                let request = done.request();
                let custody = if routes.contains_key(&request.0) {
                    None
                } else {
                    ledger_edge.custody_reply_identity(request)
                };
                if let Err(error) = bash::deliver_bash_completion(
                    &pending_responses.replies,
                    &writer_tx,
                    done,
                    (&routes, custody.as_ref(), Some(&ledger_edge)),
                    &mut live_roots,
                    &mut route_bash_cancels,
                    &shutdown,
                    &dispatch_path_metrics,
                )
                .await
                {
                    break Err(error);
                }
            }
            Some(root_id) = bash_poll_touch_rx.recv() => {
                dispatch_path_metrics.mark_frame_loop_step("RootMeta::note_activity", "", 0);
                decrement_counted_channel(&dispatch_path_metrics.bash_poll_touch_queued);
                if let Some(meta) = live_roots.get_mut(&root_id) {
                    meta.note_activity();
                }
            }
            Some(done) = identity_replay_done_rx.recv() => {
                dispatch_path_metrics.mark_frame_loop_step("finish_identity_replay", "route_bind", 0);
                finish_identity_replay(&done, &mut live_roots, &routes, &executor);
            }
            Some(completion) = maintenance_rx.recv() => {
                dispatch_path_metrics.mark_frame_loop_step("note_maintenance_completion", "", 0);
                decrement_counted_channel(&dispatch_path_metrics.maintenance_queued);
                let root_id = completion.root_id.clone();
                let response = completion.response;
                let response_is_fatal = response_is_fatal_panic(&response);
                let bind_pending = pending_binds
                    .values()
                    .any(|pending| pending.bind_root_id == root_id);
                let requiesce = if let Some(meta) = live_roots.get_mut(&root_id) {
                    if completion.kind == MaintenanceDrainKind::ConfigureTail {
                        meta.configure_tail_in_flight = false;
                    }
                    if let Some(diagnostics_on_edit) = completion.diagnostics_on_edit {
                        meta.diagnostics_on_edit = diagnostics_on_edit;
                    }
                    let defer_requeue = meta.unbound_quiesced || bind_pending;
                    note_maintenance_completion(
                        meta,
                        completion.requeue_kind,
                        response_is_fatal,
                        defer_requeue,
                    );
                    should_requiesce_after_maintenance(meta, completion.kind, bind_pending)
                } else {
                    false
                };
                if requiesce {
                    quiesce_unbound_root(&root_id, &mut live_roots, &executor);
                }
                if let Some(replay) = completion.identity_replay {
                    // An unbound root does no indexing; its retry is dropped.
                    if let Some(meta) = live_roots
                        .get_mut(&root_id)
                        .filter(|meta| !meta.unbound_quiesced && meta.identity_replay.is_none())
                    {
                        let session = replay.session();
                        let replayed = submit_identity_replay_bind(
                            &executor,
                            meta,
                            root_id.clone(),
                            replay,
                            &standing_actor,
                        );
                        let done_tx = identity_replay_done_tx.clone();
                        let done_root = root_id.clone();
                        tokio::spawn(async move {
                            let response = await_executor_response(
                                replayed,
                                "subc-bind-identity-retry".to_string(),
                            )
                            .await;
                            let _ = done_tx.send(IdentityReplayDone {
                                root_id: done_root,
                                session,
                                response,
                            });
                        });
                    }
                }
                push::clear_stale_bg_wakes_for_empty_sessions(
                    &root_id,
                    &completion.empty_bg_sessions,
                    &bg_sub_by_session,
                    &mut bg_wake_pending,
                    &bg_wake_epoch,
                );
                if let Some(keys) = completion.unacked_bg_keys {
                    bg_unacked_keys_by_root.insert(root_id.clone(), keys);
                    if let Some(ctx) = executor.actor_context(&root_id) {
                        call_yield::schedule_recovery(ctx, dispatch_path_metrics.clone());
                    }
                }
                if let Some(ctx) = executor.actor_context(&root_id) {
                    push::recover_registry_completions_after_maintenance(
                        completion.kind, &writer_tx, &dispatch_path_metrics, ctx.bash_background(),
                        &routes, &root_channels, &mut push_buffer, &root_id, lifecycle_probe.as_ref(),
                    );
                }
                record_bg_runtime_from_snapshots(
                    &dispatch_path_metrics,
                    bg_subs.len(),
                    bg_wake_pending.len(),
                    &bg_unacked_keys_by_root,
                );
                if response_is_fatal {
                    if let Some(meta) = live_roots.get_mut(&root_id) {
                        meta.maintenance_poisoned = true;
                    }
                    log_fatal_maintenance_actor();
                }
            }
            _ = deferred_wake.notified() => {}
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                pending_responses.next_deadline_poll.unwrap_or_else(Instant::now)
            )), if pending_responses.needs_deadline_poll() => {
                // State-based waits and overall deadlines explicitly retain a
                // timer. Channel-only producers never need idle registry polls.
            }
            _ = tokio::time::sleep_until(next_drain_at) => {
                // Wakes an otherwise-idle loop so the pre-turn drain check
                // above runs on schedule; the drain work itself lives there.
            }
            _ = tokio::time::sleep_until(next_maintenance_at) => {
                // Delay cache-draining maintenance until any already-ready
                // inbound route/control messages and push completions have run,
                // so maintenance does not block the actor from handling the
                // first request that arrives after a route bind is acknowledged.
                dispatch_path_metrics.mark_frame_loop_step("logging::maybe_sweep_logs", "", 0);
                crate::logging::maybe_sweep_logs();
                dispatch_path_metrics.mark_frame_loop_step("compression_events::maybe_spawn_retention", "", 0);
                let retention_registries = || shared_app.try_memory_contexts().map(|contexts| {
                    contexts
                        .into_iter()
                        .map(|(_, context)| context.bash_background().clone())
                        .collect()
                });
                // A busy database slot skips these chores for one tick; all
                // only spawn their work, and only when it is due.
                if let Some(db) = shared_app.try_db() {
                    crate::db::write_ledger::maybe_spawn_fold(db.clone());
                    crate::stale_storage::maybe_spawn(db.clone(), || {
                        shared_app.try_memory_contexts().map(|contexts| {
                            contexts.iter().map(|(_, context)| context.config()).collect()
                        })
                    });
                    crate::bash_background::persistence::retention::maybe_spawn_retention(
                        db,
                        retention_registries,
                    );
                }
                dispatch_path_metrics.mark_frame_loop_step("spawn_orphaned_lsp_child_reap", "", 0);
                orphaned_children.request(shared_app.lsp_child_registry());
                dispatch_path_metrics.mark_frame_loop_step("reap_idle_lsp_servers", "", 0);
                let now = Instant::now();
                session_identity.expire();
                push_buffer.expire(&dispatch_path_metrics);
                reap_idle_lsp_servers(now, &live_roots, &executor);
                dispatch_path_metrics.mark_frame_loop_step("reap_idle_roots_with_presence", "", 0);
                let presence = root_presence.latest();
                let mut holds = project_folders.observe(&routes, &live_roots, connection_file_path);
                let reap = reap_idle_roots_with_presence(
                    now,
                    &mut live_roots,
                    &pending_binds,
                    &root_channels,
                    &executor,
                    &dispatch_path_metrics,
                    &presence,
                );
                root_presence.request(&live_roots);
                for root_id in &reap.forgotten_deleted_roots {
                    project_folders.forget(root_id);
                    holds.remove(root_id);
                    dispatch_path_metrics.mark_frame_loop_step("purge_deleted_root_residents", "", 0);
                    bg_unacked_keys_by_root.remove(root_id);
                    let reclaim_frames = purge_deleted_root_residents(
                        root_id,
                        &mut routes,
                        &mut root_channels,
                        &mut installed_route_epochs,
                        &mut route_bash_cancels,
                        &active_tool_calls,
                        executor.as_ref(),
                        &mut retry_buffer,
                        &mut reclaimed_routes,
                        &mut session_identity,
                        &mut push_buffer,
                        &mut bg_subs,
                        &mut bg_sub_by_session,
                        &mut bg_wake_pending,
                        &mut bg_wake_epoch,
                        &mut pending_bash_asks,
                        &dispatch_path_metrics,
                        &shared_app.route_delivery_sessions,
                    );
                    for frame in reclaim_frames {
                        if frame.header.ty == FrameType::Goodbye {
                            let route = route_key(frame.header.channel, frame.header.epoch);
                            if let Err(error) = queued_call::close_admissions(route, &writer_tx, &dispatch_path_metrics, Some(&ledger_edge), Some(&run_scopes)).await {
                                break 'module_loop Err(error);
                            }
                        }
                        if let Err(error) = send_reliable_writer_frame(
                            &writer_tx,
                            &dispatch_path_metrics,
                            frame,
                            "root-reclaim terminal or route Goodbye",
                        )
                        .await
                        {
                            break 'module_loop Err(error);
                        }
                    }
                }
                if reap.evicted > 0 {
                    log::debug!("subc attach: reaped {} idle root(s)", reap.evicted);
                }
                project_folders.reconcile(project_folders::Runtime {
                    app: &shared_app, executor: &executor, dispatch, push: &push_senders,
                    standing: &standing_actor, storage: storage_dir,
                    user_config: user_config_path.as_deref(), settings: session.as_deref(),
                }, holds, &routes, &mut live_roots, &mut root_channels, &pending_binds);
                dispatch_path_metrics.mark_frame_loop_step("record_bg_runtime_from_snapshots", "", 0);
                record_bg_runtime_from_snapshots(
                    &dispatch_path_metrics,
                    bg_subs.len(),
                    bg_wake_pending.len(),
                    &bg_unacked_keys_by_root,
                );
                dispatch_path_metrics.mark_frame_loop_step("submit_due_maintenance_jobs", "", 0);
                submit_due_maintenance_jobs(
                    &executor,
                    &mut live_roots,
                    &pending_binds,
                    &bg_sub_by_session,
                    &bg_wake_pending,
                    &bg_wake_epoch,
                    &maintenance_tx,
                    &dispatch_path_metrics,
                );
                if tokio::time::Instant::now() >= next_standing_pass_at {
                    dispatch_path_metrics.mark_frame_loop_step("StandingWorker::request", "", 0);
                    standing_worker.request();
                    next_standing_pass_at = tokio::time::Instant::now()
                        + standing::STANDING_MAINTENANCE_INTERVAL;
                }
                dispatch_path_metrics.mark_frame_loop_step("IndexUpkeep::request_if_due", "", 0);
                index_upkeep.request_if_due(now, &live_roots, &pending_binds, &root_channels);
                if tokio::time::Instant::now() >= next_checkpoint_sweep_at {
                    next_checkpoint_sweep_at = tokio::time::Instant::now() + checkpoint_sweep_interval;
                    if checkpoint_sweep.as_ref().is_none_or(|task| task.is_finished()) {
                        let storage = storage_dir.to_path_buf();
                        checkpoint_sweep = Some(tokio::task::spawn_blocking(move || {
                            aft_engine::checkpoint::CheckpointStore::sweep_agent_storage(&storage);
                        }));
                    }
                }
                // Opportunistic allocator relief, independent of the idle
                // sweep: the sweep's whole-process idle gate never opens while
                // any session stays active, which let freed warm-up arenas sit
                // resident for the process lifetime (5.1 GB RSS over ~600 MB
                // live). Slack threshold + spacing live in memory.rs; the pass
                // itself runs on a detached thread.
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                {
                    let now_std = std::time::Instant::now();
                    let _ = crate::memory::spawn_allocator_slack_relief_if_due(now_std);
                }
                next_maintenance_at = tokio::time::Instant::now() + DRAIN_TICK_PERIOD;
            }
        }
        if let Some(probe) = lifecycle_probe.as_ref() {
            dispatch_path_metrics.mark_frame_loop_step(
                "SubcTestLifecycleProbe::hold_reliable_push_turn",
                "",
                0,
            );
            probe.hold_reliable_push_turn().await;
        }
    };

    management_waits.drain();
    shared_app.publish_project_folder_readers(Default::default());
    drop(claim_lifetime);
    crate::secret::consent::shutdown().await;
    shells_service.drain().await;
    folder_git_service.drain().await;
    shells_service.stop();
    dispatch_path_metrics.held_bash_calls.clear_all_progress();
    a0.stop();
    let loop_result = if matches!(loop_result, Ok(ModuleLoopExit::Graceful)) {
        candidate_requests
            .stop(&a0, &dispatch_path_metrics)
            .await
            .and(loop_result)
    } else {
        loop_result
    };
    // The exit budget runs from the drain, so the teardown between the loop
    // ending and the index flush is timed and logged as its own exit phase.
    let teardown_started = Instant::now();
    // The loop no longer promises drain ticks; teardown below may legitimately
    // take longer than a tick and must not read as a stalled frame loop.
    dispatch_path_metrics.clear_frame_loop_wake_deadline();
    shared_app.set_open_route_count(0);
    if let Some(progress) = drain_progress.as_ref() {
        let census = drain::held_request_census(
            &active_tool_calls,
            &pending_responses,
            &dispatch_path_metrics,
            &pending_bash_asks,
            &bg_subs,
            &pending_binds,
            control_replies.len(),
            &database_waits,
            &ledger_edge,
        );
        drain::report_connection_end_census(
            &census,
            progress.quiesced_reported,
            lifecycle_probe.as_ref(),
        );
    }
    crate::local_secret::authorization::runtime_ended();
    health_rollup_worker.shutdown();
    if let Some(worker) = bus_worker {
        worker.shutdown();
    }
    speech_runtime.stop_monitor(&mut scope_describe_task).await;
    shell_detaches.finish(&ledger_edge, &executor).await;
    drop(approval_watch);
    drop(settings_notes);
    if let Some(task) = settings_worker {
        task.abort();
    }
    if let Some(task) = readiness_task {
        task.abort();
        let _ = task.await;
    }

    connection_cancel.cancel();
    ledger_edge.close();
    step_order.clear();
    cancel_all_active_tool_calls(&active_tool_calls, executor.as_ref(), "connection teardown");
    let setup_drain_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while pending_deferred_setups.count.load(Ordering::SeqCst) != 0
        && tokio::time::Instant::now() < setup_drain_deadline
    {
        tokio::select! {
            biased;
            Some(pending) = deferred_response_rx.recv() => pending_responses.register(pending),
            _ = pending_deferred_setups.changed.notified() => {}
            _ = tokio::time::sleep_until(setup_drain_deadline) => break,
        }
    }
    if pending_deferred_setups.count.load(Ordering::SeqCst) != 0 {
        tracing::warn!(
            reason = "timeout",
            "subc attach: timed out waiting for deferred response setup registration during shutdown"
        );
    }
    while let Ok(pending) = deferred_response_rx.try_recv() {
        pending_responses.register(pending);
    }
    for resolved in pending_responses.drain_on_shutdown(executor.as_ref()) {
        if let Err(error) = pending_responses
            .replies
            .deliver(
                &writer_tx,
                resolved,
                &routes,
                &mut live_roots,
                executor.as_ref(),
                &active_tool_calls,
                &shutdown,
                &dispatch_path_metrics,
                tool_response_body_limit,
            )
            .await
        {
            tracing::warn!(code = error.code(), error = %error, "subc failed to send a deferred response during shutdown");
        }
    }
    drop(pending_responses);
    // Channel-0 Goodbye, EOF, and fatal exits bypass per-route Goodbye. Settle
    // their root lifecycle state before loop-owned routing metadata is dropped.
    quiesce_connection_roots(
        &mut live_roots,
        &mut pending_binds,
        &mut routes,
        &mut root_channels,
        &mut installed_route_epochs,
        &mut route_bash_cancels,
        &active_tool_calls,
        &executor,
        &shared_app.route_delivery_sessions,
        connection_end_lsp,
    );

    let mut loop_result = loop_result;
    if !pending_bash_asks.is_empty() {
        let no_routes: HashMap<RouteChannel, RouteIdentity> = HashMap::new();
        if let Err(error) = settle_all_pending_bash_asks(
            &writer_tx,
            &mut pending_bash_asks,
            &no_routes,
            &mut live_roots,
            &mut route_bash_cancels,
            &shutdown,
            &dispatch_path_metrics,
        )
        .await
        {
            loop_result = loop_result.and(Err(error));
        }
    }

    // No new relay can enter after the frame loop. Retire the speech owner
    // before joining the writer: its runtime also owns a control sender.
    // Relays may still enqueue bot writes or finish durable state. Their work
    // guards retain the serving/storage locks until both operations finish.
    speech_runtime.retire();
    // The run-scope coordinator owns a writer sender even when no run is live.
    // Release it before joining the writer so an idle connection can drain.
    drop(run_scopes);
    // The daemon control handle also holds a writer sender. The loop keeps it
    // so flow reads can ask the daemon whether their parent scope is still
    // live; the writer tasks cannot drain while the handle is alive.
    if let Some(sender) = agent_commands {
        sender.stop().await;
    }
    drop(control);
    drop(remote_calls);
    a0.stop();
    drop(a0);
    drop(writer_tx);
    drop(pong_tx);
    // Let claimed deferred terminals drain through the ledger proxy. If the
    // proxy has to be aborted, its closed receiver releases the deferred sender.
    if tokio::time::timeout(Duration::from_secs(5), &mut ledger_writer_task)
        .await
        .is_err()
    {
        ledger_writer_task.abort();
    }
    let _ = deferred_reply_task.await;
    // The reader keeps consuming input until here: aborting it earlier could
    // leave unread bytes in the socket, and closing over them resets the
    // connection, losing the frames written above.
    let ConnectionClose {
        writer: writer_result,
        input_ended,
    } = close_daemon_connection(reader_rx, reader_task, writer_task).await;
    dispatch_path_metrics.close_shell_reply_connection(writer_result.is_err());
    log::debug!("subc attach: connection closed; daemon input ended first: {input_ended}");
    log::info!(
        "subc exit phase=loop_teardown elapsed_ms={}",
        teardown_started.elapsed().as_millis()
    );
    classify_connection_end(loop_result, writer_result, drain_progress.is_some())
}

fn log_fatal_executor_response() {
    tracing::warn!(
        code = "actor_fatal",
        "subc attach: fatal executor response requested teardown"
    );
}

fn log_connection_ended_without_goodbye() {
    tracing::warn!(
        reason = "closed_without_goodbye",
        "subc attach: daemon connection ended without Goodbye; exiting for restart"
    );
}

fn log_daemon_goodbye() {
    tracing::info!("subc attach: received channel-0 Goodbye");
}

fn log_fatal_maintenance_actor() {
    tracing::warn!(code = "actor_fatal", "subc maintenance found a fatal actor; deferring teardown until a route request can be refused");
}

/// Decides how the module loop ended once the connection is gone.
///
/// An I/O failure that only says the daemon closed the socket (see
/// [`SubcError::is_connection_closed`]) is an end of the connection, not a
/// module failure: it used to surface as "subc attach failed" and exit 1,
/// which the supervisor records as a crash. After a `module.draining` notice
/// the daemon is ending this module on purpose (a restart or its own
/// shutdown), so however the connection then ends, the exit is the clean one.
/// Without that notice a lost connection stays the connection-lost exit, so
/// the supervisor still respawns the module.
pub(super) fn classify_connection_end(
    loop_result: Result<ModuleLoopExit, SubcError>,
    writer_result: Result<(), SubcError>,
    drain_announced: bool,
) -> Result<ModuleLoopExit, SubcError> {
    let exit = match loop_result {
        Err(error) if error.is_connection_closed() => {
            tracing::warn!(code = error.code(), error = %error, "subc daemon connection closed during module operation");
            ModuleLoopExit::ConnectionLost
        }
        Err(error) => return Err(error),
        Ok(exit) => exit,
    };
    match writer_result {
        Ok(()) => {}
        Err(error) if error.is_connection_closed() => {
            tracing::info!(code = error.code(), error = %error, "subc daemon connection was closed during final writes");
        }
        Err(error) => return Err(error),
    }
    if exit == ModuleLoopExit::ConnectionLost && drain_announced {
        tracing::info!(
            reason = "daemon_draining",
            "subc attach: daemon closed the connection after its module.draining notice; supervisor-initiated shutdown, exiting 0"
        );
        return Ok(ModuleLoopExit::Graceful);
    }
    Ok(exit)
}

fn spawn_stall_watchdog(
    dispatch_path_metrics: &Arc<DispatchPathMetrics>,
    executor: &Executor,
    storage_dir: &Path,
    config_override: Option<stall_watchdog::StallWatchdogConfig>,
) -> Option<stall_watchdog::StallWatchdog> {
    let markers: Vec<Box<dyn stall_watchdog::LivenessMarker>> = vec![
        Box::new(stall_watchdog::FrameLoopMarker(
            Arc::clone(dispatch_path_metrics),
            executor.scheduler_lock_diagnostics(),
        )),
        Box::new(stall_watchdog::DispatchLoopMarker(
            executor.dispatch_loop_liveness(),
        )),
    ];
    match stall_watchdog::StallWatchdog::spawn(
        markers,
        Arc::clone(&dispatch_path_metrics.stall_stats),
        config_override
            .unwrap_or_else(|| stall_watchdog::StallWatchdogConfig::production(storage_dir)),
    ) {
        Ok(watchdog) => Some(watchdog),
        Err(error) => {
            tracing::warn!(code = ?error.kind(), error = %error, "stall watchdog thread could not start");
            None
        }
    }
}
