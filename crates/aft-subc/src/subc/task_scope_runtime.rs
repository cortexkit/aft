use super::*;

#[cfg(feature = "test-hooks")]
pub(super) mod display_startup_observer {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Step {
        Registered,
        StartingBus,
        StartedDisplay,
    }

    type Observer = (
        mpsc::UnboundedSender<SubcLifecycleEvent>,
        mpsc::UnboundedSender<Step>,
    );
    static OBSERVER: StdMutex<Option<Observer>> = StdMutex::new(None);

    pub fn install_startup_observer(
        lifecycle: mpsc::UnboundedSender<SubcLifecycleEvent>,
        order: mpsc::UnboundedSender<Step>,
    ) {
        *OBSERVER.lock().unwrap() = Some((lifecycle, order));
    }

    pub(super) fn observe(probe: Option<&SubcTestLifecycleProbe>, step: Step) {
        if let Some((invocation, order)) = OBSERVER.lock().unwrap().as_ref() {
            if probe.is_some_and(|probe| probe.events_tx.same_channel(invocation)) {
                order.send(step).expect("startup order receiver");
            }
        }
    }
}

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

pub fn run_subc_mode_with_probe(
    connection_file_path: &Path,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
    lifecycle_probe: Option<SubcTestLifecycleProbe>,
    registration: Option<AdoptedRegistration>,
) -> Result<(), SubcError> {
    lower_hooks::register();
    #[cfg(feature = "test-hooks")]
    display_startup_observer::observe(
        lifecycle_probe.as_ref(),
        display_startup_observer::Step::Registered,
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
) {
    #[cfg(feature = "test-hooks")]
    display_startup_observer::observe(_probe, display_startup_observer::Step::StartingBus);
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
    #[cfg(feature = "test-hooks")]
    display_startup_observer::observe(_probe, display_startup_observer::Step::StartedDisplay);
    (bus, bus_health)
}

// A current-thread runtime polls its root future on the thread calling
// block_on. Windows gives the process main thread only a 1 MiB stack; the
// module loop and its callees need headroom even with their futures boxed.
pub const MODULE_RUNTIME_STACK_BYTES: usize = 16 * 1024 * 1024;

pub fn with_module_runtime_stack<T: Send>(run: impl FnOnce() -> T + Send) -> io::Result<T> {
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

pub fn run_subc_mode_inner(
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
pub fn heap_module_future<F: std::future::Future>(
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
    run_module_loop_with_frame_hooks(
        read,
        write,
        connection_file_path,
        shared_app,
        executor,
        dispatch,
        user_config_path,
        allow_native_passthrough,
        tool_response_body_limit,
        lifecycle_probe,
        storage_dir,
        connection_end_lsp,
        runtime_metrics,
        #[cfg(test)]
        standing_actor_override,
        #[cfg(not(test))]
        None,
        #[cfg(test)]
        watchdog_test,
        #[cfg(not(test))]
        None,
    )
    .await
}

/// Run the test frame loop with observers or a standing-actor fixture.
#[cfg(any(test, feature = "test-hooks"))]
pub async fn run_module_loop_with_frame_hooks<R, W>(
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
    standing_actor_override: Option<Arc<standing::StandingActor>>,
    watchdog_test: Option<stall_watchdog::FrameLoopTestHooks>,
) -> Result<ModuleLoopExit, SubcError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // Like the native entry point, keep the frame loop on the heap. Wire tests
    // hold it alongside the daemon-side future on the test thread's stack.
    heap_module_future(|| {
        run_module_loop_with_task_scopes(
            read,
            write,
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
            standing_actor_override,
            watchdog_test,
        )
    })
    .await
}
