//! Daemon authentication, initial attach retries, and runtime entry points.

use super::*;

/// Per-attempt handshake deadline. The initial attach loop has a separate total
/// budget so a stalled peer cannot consume an unbounded supervisor launch window.
pub(super) const AUTH_DEADLINE: Duration = Duration::from_secs(5);
const ATTACH_RETRY_BUDGET: Duration = Duration::from_secs(60);
const ATTACH_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const ATTACH_RETRY_MAX_BACKOFF: Duration = Duration::from_secs(5);
const ATTACH_RETRY_JITTER_PERCENT: u64 = 20;

/// Correlation id for the initial ModuleHello (channel 0).
pub const HELLO_CORR: u64 = 1;

/// Sync command dispatch, passed in from `main` (the binary owns the command
/// table). Invoked only inside executor jobs in subc mode.
pub type DispatchFn = fn(RawRequest, &AppContext) -> Response;

/// Production-wire test entry with an owned health-publication rendezvous.
#[doc(hidden)]
pub fn run_subc_mode_for_test_with_health_rollup_probe(
    connection_file_path: &Path,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
    health_rollup: SubcTestHealthRollupProbe,
) -> Result<(), SubcError> {
    let (events_tx, _events_rx) = mpsc::unbounded_channel();
    let mut probe = SubcTestLifecycleProbe::new(events_tx);
    probe.health_rollup = Some(health_rollup);
    run_subc_mode_with_probe(
        connection_file_path,
        ctx,
        executor,
        dispatch,
        user_config_path,
        Some(probe),
        None,
    )
}

pub(super) fn run_subc_mode_on_runtime_thread(
    connection_file_path: &Path,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
    allow_native_passthrough: bool,
    tool_response_body_limit: usize,
    lifecycle_probe: Option<SubcTestLifecycleProbe>,
    registration: Option<AdoptedRegistration>,
) -> Result<(), SubcError> {
    // Before any database opens: this process admits keyed calls, so it is
    // the one that recovers the call ledger after a restart.
    crate::db::call_ledger::mark_provider_process();
    let _daemon_storage_lease = crate::root_cache::acquire_daemon_storage_lease(&ctx.storage_dir())
        .map_err(SubcError::StorageLease)?;
    let (runtime, dispatch_path_metrics, adopted) = match registration {
        Some(channel) => (channel.runtime, channel.metrics, Some(channel.stream)),
        None => {
            let metrics = Arc::new(DispatchPathMetrics::new());
            let runtime = metrics.frame_loop_runtime().map_err(SubcError::Runtime)?;
            (runtime, metrics, None)
        }
    };

    let executor_for_loop = Arc::clone(&executor);
    let loop_result = runtime.block_on(async move {
        let shared_app = ctx.app();
        // Stall captures land under `<storage>/diagnostics`.
        let storage_dir = ctx.storage_dir();
        if registration::identity_ready() {
            crate::agent_commands::enable(&storage_dir);
        }
        let using_registration = adopted.is_some();
        let stream: Box<dyn subc_client_rs::ModuleStream> = match adopted {
            Some(stream) => registration::authenticate(stream, connection_file_path).await?,
            None => Box::new(
                connect_and_authenticate(connection_file_path, lifecycle_probe.as_ref()).await?,
            ),
        };
        tracing::info!(
            path = %connection_file_path.display(),
            "subc attach authenticated to the daemon"
        );
        crate::semantic_index::set_onnx_runtime_install_storage(&storage_dir);
        let (read_half, write_half) = tokio::io::split(stream);
        heap_module_future(|| {
            run_module_loop_with_task_scopes(
                Box::new(read_half),
                Box::new(write_half),
                connection_file_path,
                shared_app,
                executor_for_loop,
                dispatch,
                user_config_path,
                allow_native_passthrough,
                tool_response_body_limit,
                lifecycle_probe,
                &storage_dir,
                Some(ctx),
                // The exit phase below takes and shuts down every root's servers.
                QuiescedLsp::LeaveForExitSweep,
                Some(dispatch_path_metrics),
                using_registration,
                #[cfg(test)]
                None,
                #[cfg(test)]
                None,
            )
        })
        .await
    });

    let exit_started = Instant::now();
    let actor_contexts = executor.actor_contexts();
    log::info!("subc exit phase=drain_done elapsed_ms=0");
    runtime.block_on(super::rich_ui::display::stop());
    let mut clients = Vec::new();
    let mut document_lists = Vec::new();
    for actor_ctx in &actor_contexts {
        actor_ctx.provisional_identity_retry().shutdown();
        document_lists.extend(actor_ctx.checkpoint_documents_on_exit());
        // Connection teardown left every root's running servers in its
        // manager (`QuiescedLsp::LeaveForExitSweep`), so they are all stopped
        // here under the one shared budget below.
        clients.extend(actor_ctx.lsp().take_all_clients());
        actor_ctx.bash_background().detach();
    }
    let registry = actor_contexts
        .first()
        .map(|ctx| ctx.app().lsp_child_registry());
    log::info!(
        "subc exit phase=lsp_shutdown servers={} budget_ms={} elapsed_ms={}",
        clients.len(),
        crate::lsp::manager::LSP_SHUTDOWN_ALL_BUDGET.as_millis(),
        exit_started.elapsed().as_millis()
    );
    record_exit_phase_event("lsp_shutdown", "start");
    if let Some(registry) = registry {
        crate::lsp::manager::LspManager::shutdown_at_process_exit(clients, registry);
    }
    record_exit_phase_event("lsp_shutdown", "end");
    AppContext::wait_for_document_lists(document_lists);
    log::info!(
        "subc exit phase=lsp_done elapsed_ms={}",
        exit_started.elapsed().as_millis()
    );

    log::info!(
        "subc exit phase=runtime_shutdown_start budget_ms={} elapsed_ms={}",
        EXIT_RUNTIME_SHUTDOWN_WAIT.as_millis(),
        exit_started.elapsed().as_millis()
    );

    // Dropping a tokio runtime waits, without limit, for every blocking-pool
    // thread to finish, idle ones included, and on a loaded machine each of
    // those threads has to be scheduled before it can be joined. Nothing on
    // the pool matters once the connection is gone, so the wait is capped
    // and any thread still running is left to process exit.
    runtime.shutdown_timeout(EXIT_RUNTIME_SHUTDOWN_WAIT);
    log::info!(
        "subc exit phase=runtime_shutdown elapsed_ms={}",
        exit_started.elapsed().as_millis()
    );
    // Only the first exit in a process records its clocks; `main` reads them
    // for the phases it runs after this function returns.
    let _ = EXIT_STARTED.set(exit_started);
    let _ = EXIT_TAIL_DEADLINE.set(Instant::now() + EXIT_TAIL_BUDGET);

    match loop_result {
        Ok(exit) => module_loop_exit_result(exit),
        Err(error) => Err(error),
    }
}

/// Test-only entry that enables the non-manifest native-command passthrough on
/// route channels. Integration tests drive synthetic native commands (`glob`,
/// `callers`, `subc_test_echo_session`, …) through the executor to exercise
/// mechanics; production callers use [`run_subc_mode`], which fails closed.
#[doc(hidden)]
pub fn run_subc_mode_for_test(
    connection_file_path: &Path,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
) -> Result<(), SubcError> {
    run_subc_mode_inner(
        connection_file_path,
        ctx,
        executor,
        dispatch,
        user_config_path,
        true,
        MAX_FRAME_BODY_LEN as usize,
        None,
        None,
    )
}

/// Test-only entry that lowers the effective tool-response body limit without
/// allocating a 64 MiB fixture. The fixed fallback envelope needs 4 KiB of room.
#[doc(hidden)]
pub fn run_subc_mode_for_test_with_response_body_limit(
    connection_file_path: &Path,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
    tool_response_body_limit: usize,
) -> Result<(), SubcError> {
    assert!((4 * 1_024..=MAX_FRAME_BODY_LEN as usize).contains(&tool_response_body_limit));
    run_subc_mode_inner(
        connection_file_path,
        ctx,
        executor,
        dispatch,
        user_config_path,
        true,
        tool_response_body_limit,
        None,
        None,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AttachErrorClass {
    Transient,
    Permanent,
}

impl fmt::Display for AttachErrorClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transient => f.write_str("transient"),
            Self::Permanent => f.write_str("permanent"),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct AttachRetryPolicy {
    pub(super) budget: Duration,
    pub(super) initial_backoff: Duration,
    pub(super) max_backoff: Duration,
    pub(super) jitter_percent: u64,
}

const ATTACH_RETRY_POLICY: AttachRetryPolicy = AttachRetryPolicy {
    budget: ATTACH_RETRY_BUDGET,
    initial_backoff: ATTACH_RETRY_INITIAL_BACKOFF,
    max_backoff: ATTACH_RETRY_MAX_BACKOFF,
    jitter_percent: ATTACH_RETRY_JITTER_PERCENT,
};

/// Retry only failures that can be caused by a daemon bounce or an interrupted
/// handshake. Protocol and credential failures are permanent for this process.
pub(super) fn classify_attach_error(error: &SubcError) -> AttachErrorClass {
    let transient = match error {
        SubcError::Connect { source, .. } => is_transient_attach_io(source.kind()),
        SubcError::Auth { source, .. } => match source {
            subc_transport::AuthError::Timeout { .. }
            | subc_transport::AuthError::UnexpectedEof { .. } => true,
            subc_transport::AuthError::Io { source, .. } => is_transient_attach_io(source.kind()),
            _ => false,
        },
        _ => false,
    };
    if transient {
        AttachErrorClass::Transient
    } else {
        AttachErrorClass::Permanent
    }
}

fn is_transient_attach_io(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::TimedOut
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
    )
}

/// Read the connection file → resolve the first endpoint → TCP connect → HMAC
/// handshake. Transient initial-attach failures retry on fresh sockets and reread
/// the file so a daemon bounce can publish a new endpoint or authentication key.
async fn connect_and_authenticate(
    connection_file_path: &Path,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) -> Result<TcpStream, SubcError> {
    connect_and_authenticate_with_policy(connection_file_path, ATTACH_RETRY_POLICY, lifecycle_probe)
        .await
}

pub(super) async fn connect_and_authenticate_with_policy(
    connection_file_path: &Path,
    policy: AttachRetryPolicy,
    lifecycle_probe: Option<&SubcTestLifecycleProbe>,
) -> Result<TcpStream, SubcError> {
    let started_at = Instant::now();
    let deadline = started_at + policy.budget;
    let mut attempt = 0_u32;
    let mut backoff = policy.initial_backoff;
    let mut history = Vec::new();

    loop {
        attempt = attempt.saturating_add(1);
        let error = match connect_and_authenticate_once(connection_file_path, deadline).await {
            Ok(stream) => return Ok(stream),
            Err(error) => error,
        };
        let class = classify_attach_error(&error);
        let will_retry = class != AttachErrorClass::Permanent;
        if let Some(probe) = lifecycle_probe {
            probe.attach_decision(attempt, will_retry);
        }
        let error_text = error.to_string().lines().collect::<Vec<_>>().join(" ");
        history.push(format!("attempt {attempt} [{class}]: {error_text}"));

        if !will_retry {
            log_attach_final_failure(started_at.elapsed(), &history);
            return Err(error);
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            log_attach_final_failure(started_at.elapsed(), &history);
            return Err(error);
        }

        let delay = jittered_attach_delay(backoff, policy.jitter_percent, attempt).min(remaining);
        log::info!(
            "subc attach retry: attempt {attempt} failed; error_class={class}; error={error_text}; next_delay={delay:?}"
        );
        tokio::time::sleep(delay).await;

        if Instant::now() >= deadline {
            log_attach_final_failure(started_at.elapsed(), &history);
            return Err(error);
        }
        backoff = backoff.saturating_mul(2).min(policy.max_backoff);
    }
}

fn jittered_attach_delay(base: Duration, jitter_percent: u64, attempt: u32) -> Duration {
    let jitter_percent = jitter_percent.min(100);
    if jitter_percent == 0 {
        return base;
    }

    let mut random_bytes = [0_u8; 8];
    let random = if getrandom::fill(&mut random_bytes).is_ok() {
        u64::from_le_bytes(random_bytes)
    } else {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos();
        u64::from(timestamp) ^ u64::from(attempt)
    };
    let span = jitter_percent.saturating_mul(2).saturating_add(1);
    let multiplier_percent = 100 - jitter_percent + random % span;
    let base_millis = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    Duration::from_millis(base_millis.saturating_mul(multiplier_percent) / 100)
}

fn log_attach_final_failure(elapsed: Duration, history: &[String]) {
    tracing::error!(
        attempt_count = history.len(),
        elapsed_ms = elapsed.as_millis(),
        error_history = %history.join(" | "),
        "subc initial attach failed"
    );
}

async fn connect_and_authenticate_once(
    connection_file_path: &Path,
    deadline: Instant,
) -> Result<TcpStream, SubcError> {
    // This read intentionally lives inside the per-attempt function. The daemon
    // publishes connection files atomically and may change both port and key.
    let conn = connection_file::read_for_client(connection_file_path).map_err(|source| {
        SubcError::ConnectionFile {
            path: connection_file_path.to_path_buf(),
            source,
        }
    })?;

    let endpoint = conn
        .endpoints
        .first()
        .ok_or_else(|| SubcError::NoEndpoint {
            path: connection_file_path.to_path_buf(),
        })?;
    let endpoint_label = format!("{}:{}", endpoint.host, endpoint.port);
    let ip = endpoint
        .host
        .parse::<IpAddr>()
        .map_err(|_| SubcError::InvalidEndpoint {
            path: connection_file_path.to_path_buf(),
            endpoint: endpoint_label.clone(),
        })?;
    let addr = SocketAddr::new(ip, endpoint.port);

    let connect_budget = deadline.saturating_duration_since(Instant::now());
    let mut stream = tokio::time::timeout(connect_budget, TcpStream::connect(addr))
        .await
        .map_err(|_| SubcError::Connect {
            endpoint: endpoint_label.clone(),
            source: io::Error::new(
                io::ErrorKind::TimedOut,
                "initial subc attach retry budget elapsed during TCP connect",
            ),
        })?
        .map_err(|source| SubcError::Connect {
            endpoint: endpoint_label.clone(),
            source,
        })?;
    stream
        .set_nodelay(true)
        .map_err(|source| SubcError::Connect {
            endpoint: endpoint_label.clone(),
            source,
        })?;

    let auth_budget = AUTH_DEADLINE.min(deadline.saturating_duration_since(Instant::now()));
    authenticate_client(&mut stream, &conn, auth_budget)
        .await
        .map_err(|source| SubcError::Auth {
            endpoint: endpoint_label,
            source,
        })?;

    Ok(stream)
}
