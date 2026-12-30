use super::*;

#[cfg(test)]
#[path = "task_scope_runtime/display_hook_tests.rs"]
mod display_hook_tests;

/// Entry point for `aft --subc <connection-file>`. Synchronous on the outside;
/// owns an isolated current-thread tokio runtime on a dedicated, explicitly
/// sized stack for the async transport. The caller joins that thread.
/// Returns `Err` (fail-loud) on any connect/auth/protocol failure — we never
/// fall back to a standalone indexer: it could publish an independent index
/// while the daemon still serves the same checkout.
pub fn run_subc_mode(
    connection_file_path: &Path,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
) -> Result<(), SubcError> {
    run_subc_mode_with_registration(
        connection_file_path,
        ctx,
        executor,
        dispatch,
        user_config_path,
        None,
    )
}

#[doc(hidden)]
pub fn run_subc_mode_with_registration(
    connection_file_path: &Path,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
    registration: Option<AdoptedRegistration>,
) -> Result<(), SubcError> {
    lower_hooks::register();
    perf_sweep::initialize();
    run_subc_mode_with_probe(
        connection_file_path,
        ctx,
        executor,
        dispatch,
        user_config_path,
        None,
        registration,
    )
}

pub(super) fn run_subc_mode_with_probe(
    connection_file_path: &Path,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
    lifecycle_probe: Option<SubcTestLifecycleProbe>,
    registration: Option<AdoptedRegistration>,
) -> Result<(), SubcError> {
    lower_hooks::register();
    #[cfg(test)]
    display_hook_tests::observe(
        lifecycle_probe.as_ref(),
        display_hook_tests::Step::Registered,
    );
    // This entry point accepts only tools AFT advertises in its HELLO manifest.
    // A separate test entry point can also dispatch synthetic native commands.
    run_subc_mode_inner(
        connection_file_path,
        ctx,
        executor,
        dispatch,
        user_config_path,
        false,
        wire::CLIENT_REPLY_BODY_LIMIT,
        lifecycle_probe,
        registration,
    )
}

pub(super) fn start_publication_services(
    connection: &Path,
    app: &Arc<App>,
    storage_dir: &Path,
    _probe: Option<&SubcTestLifecycleProbe>,
) -> (
    Option<crate::late_result_bus::Worker>,
    crate::late_result_bus::ConnectionHealth,
    Option<aft_base::spend_usage::Reporter>,
) {
    #[cfg(test)]
    display_hook_tests::observe(_probe, display_hook_tests::Step::StartingBus);
    let bus_health = crate::late_result_bus::ConnectionHealth::connecting();
    let bus = crate::late_result_bus::start(
        Arc::clone(app),
        connection.to_path_buf(),
        storage_dir.join("aft.db"),
        bus_health.clone(),
    );
    #[cfg(target_os = "macos")]
    consent::start_macos_permission_cleanup(Arc::clone(app), storage_dir.join("aft.db"));
    rich_ui::display::start(connection, app, storage_dir);
    #[cfg(test)]
    display_hook_tests::observe(_probe, display_hook_tests::Step::StartedDisplay);
    let spend = aft_base::registration::module_consumer_allowed()
        .then(|| aft_base::spend_usage::start(connection.to_path_buf()))
        .flatten();
    runner_notices::install(connection.to_path_buf());
    consent::sandbox_escape::head_route::install(connection.to_path_buf());
    (bus, bus_health, spend)
}

pub(super) fn initial_dispatch_metrics(
    runtime_metrics: Option<Arc<DispatchPathMetrics>>,
    executor: &Arc<Executor>,
    probe: Option<&SubcTestLifecycleProbe>,
) -> Arc<DispatchPathMetrics> {
    let metrics = runtime_metrics.unwrap_or_else(|| Arc::new(DispatchPathMetrics::new()));
    metrics.watch_delivery.install(executor);
    if let Some(probe) = probe {
        *metrics
            .lifecycle_probe
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(probe.clone());
    }
    metrics
}

pub(super) fn start_claim_services(
    using_registration: bool,
    control: &Arc<readiness::DaemonControl>,
    storage_dir: &Path,
) -> Result<Option<tokio_util::sync::DropGuard>, SubcError> {
    if !using_registration {
        return Ok(None);
    }
    let minter = registration::install_minter(control)?;
    crate::agent_commands::enable(storage_dir);
    Ok(Some(minter))
}

// A current-thread runtime polls its root future on the thread calling
// block_on. Windows gives the process main thread only a 1 MiB stack; the
// module loop and its callees need headroom even with their futures boxed.
pub const MODULE_RUNTIME_STACK_BYTES: usize = 16 * 1024 * 1024;

/// A test's module loop on a thread of its own, with the stack that it has in
/// AFT. A plain test thread has 2 MiB, which a debug build can overflow.
#[cfg(test)]
pub(super) fn spawn_module_loop<T: Send + 'static>(
    run: impl FnOnce() -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    std::thread::Builder::new()
        .stack_size(MODULE_RUNTIME_STACK_BYTES)
        .spawn(run)
        .unwrap()
}

pub(super) fn with_module_runtime_stack<T: Send>(run: impl FnOnce() -> T + Send) -> io::Result<T> {
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("aft-subc-runtime".to_string())
            .stack_size(MODULE_RUNTIME_STACK_BYTES)
            .spawn_scoped(scope, run)?;
        match worker.join() {
            Ok(result) => Ok(result),
            // Keep the original panic payload and unwind the caller, rather
            // than turning a module panic into a clean stop or a new panic.
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

pub(super) fn run_subc_mode_inner(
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
    with_module_runtime_stack(move || {
        run_subc_mode_on_runtime_thread(
            connection_file_path,
            ctx,
            executor,
            dispatch,
            user_config_path,
            allow_native_passthrough,
            tool_response_body_limit,
            lifecycle_probe,
            registration,
        )
    })
    .map_err(SubcError::RuntimeThread)?
}

// Construct the large protocol future in a separate stack frame, then keep its
// state on the heap while polling. Native Windows main threads have a smaller
// default stack than Rust worker threads, and must still handle ordinary calls.
#[inline(never)]
pub(super) fn heap_module_future<F: std::future::Future>(
    build: impl FnOnce() -> F,
) -> std::pin::Pin<Box<F>> {
    Box::pin(build())
}

/// Test entry point for the module frame loop.
#[cfg(any(test, feature = "test-hooks"))]
pub async fn run_module_loop<R, W>(
    read: R,
    write: W,
    connection_file_path: &Path,
    shared_app: Arc<App>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
    allow_native_passthrough: bool,
    tool_response_body_limit: usize,
    lifecycle_probe: Option<SubcTestLifecycleProbe>,
    storage_dir: &Path,
    connection_end_lsp: QuiescedLsp,
    runtime_metrics: Option<Arc<DispatchPathMetrics>>,
    #[cfg(test)] standing_actor_override: Option<Arc<standing::StandingActor>>,
    #[cfg(test)] watchdog_test: Option<stall_watchdog::FrameLoopTestHooks>,
) -> Result<ModuleLoopExit, SubcError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // Like the native entry point, keep the frame loop on the heap. Wire tests
    // hold it alongside the daemon-side future on the test thread's stack.
    heap_module_future(|| {
        run_module_loop_with_task_scopes(
            Box::new(read),
            Box::new(write),
            connection_file_path,
            shared_app,
            executor,
            dispatch,
            user_config_path,
            allow_native_passthrough,
            tool_response_body_limit,
            lifecycle_probe,
            storage_dir,
            None,
            connection_end_lsp,
            runtime_metrics,
            false,
            #[cfg(test)]
            standing_actor_override,
            #[cfg(test)]
            watchdog_test,
        )
    })
    .await
}
