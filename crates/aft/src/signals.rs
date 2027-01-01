#[cfg(unix)]
use crate::startup::exit_after_log_flush;
use aft::bash_background::BgTaskRegistry;
use aft::context::AppContext;
use aft::lsp::child_registry::LspChildRegistry;
use std::sync::Arc;

#[cfg(unix)]
pub(crate) fn install_signal_handler(
    bg_registries: Vec<BgTaskRegistry>,
    lsp_children: LspChildRegistry,
) {
    let signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
    ]);
    let Ok(mut signals) = signals else {
        if let Err(error) = signals {
            tracing::error!(code = ?error.kind(), error = %error, "failed to install signal handlers");
        }
        return;
    };

    std::thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            // Plugin restarts can SIGTERM the bridge while background bash jobs
            // are still running. Detach first so child handles are not killed by
            // Rust drop glue and can be rehydrated from disk.
            for registry in &bg_registries {
                registry.detach();
            }
            // Kill LSP children synchronously before exit. Without this, LSP
            // child processes (typescript-language-server, biome lsp-proxy,
            // etc.) get orphaned to PID 1 because process::exit bypasses the
            // graceful shutdown path that LspManager::shutdown_all uses on
            // the natural stdin-closed exit. Graceful shutdown takes up to
            // 5s per server (shutdown request + exit notification + poll),
            // which is too slow for a signal handler — we SIGKILL instead.
            let killed = lsp_children.kill_all();
            if killed > 0 {
                aft::slog_info!("signal {}: killed {} LSP child process(es)", signal, killed);
            }
            aft::ort_lifecycle::exit_process(exit_after_log_flush(128 + signal));
        }
    });
}

#[cfg(unix)]
pub(crate) fn install_subc_signal_handler(
    executor: Arc<aft::context::Executor>,
    initial_ctx: Arc<AppContext>,
    lsp_children: LspChildRegistry,
) {
    let signals = signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
    ]);
    let Ok(mut signals) = signals else {
        if let Err(error) = signals {
            tracing::error!(code = ?error.kind(), error = %error, "failed to install subc signal handlers");
        }
        return;
    };

    std::thread::spawn(move || {
        if let Some(signal) = signals.forever().next() {
            // When this process is shutting down during a subc drain, it may
            // receive SIGTERM before the async cleanup code runs. Detach each
            // live actor's background registry now so any running bash
            // subprocesses keep their task metadata and can be recovered after
            // the process restarts.
            let mut contexts = executor.actor_contexts();
            if !contexts.iter().any(|ctx| Arc::ptr_eq(ctx, &initial_ctx)) {
                contexts.push(Arc::clone(&initial_ctx));
            }
            for actor_ctx in &contexts {
                actor_ctx.bash_background().detach();
            }
            let killed = lsp_children.kill_all();
            if killed > 0 {
                aft::slog_info!(
                    "subc signal {}: killed {} LSP child process(es)",
                    signal,
                    killed
                );
            }
            aft::ort_lifecycle::exit_process(exit_after_log_flush(128 + signal));
        }
    });
}

#[cfg(not(unix))]
pub(crate) fn install_subc_signal_handler(
    _executor: Arc<aft::context::Executor>,
    initial_ctx: Arc<AppContext>,
    lsp_children: LspChildRegistry,
) {
    install_signal_handler(vec![initial_ctx.bash_background().clone()], lsp_children);
}

#[cfg(not(unix))]
static WINDOWS_SIGNAL_REGISTRIES: std::sync::OnceLock<(Vec<BgTaskRegistry>, LspChildRegistry)> =
    std::sync::OnceLock::new();

#[cfg(windows)]
unsafe extern "system" fn windows_console_handler(ctrl_type: u32) -> i32 {
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_LOGOFF_EVENT: u32 = 5;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    if matches!(
        ctrl_type,
        CTRL_C_EVENT
            | CTRL_BREAK_EVENT
            | CTRL_CLOSE_EVENT
            | CTRL_LOGOFF_EVENT
            | CTRL_SHUTDOWN_EVENT
    ) {
        // Windows keeps AFT running after Ctrl+C or Ctrl+Break is handled.
        // Stop accepting installer children only for events that end the process.
        if matches!(
            ctrl_type,
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
        ) {
            aft_engine::shutdown_lsp_install_processes_at_exit();
        }
        if let Some((bg_registries, lsp_children)) = WINDOWS_SIGNAL_REGISTRIES.get() {
            for registry in bg_registries {
                registry.detach();
            }
            let killed = lsp_children.kill_all();
            if killed > 0 {
                aft::slog_info!(
                    "windows console event {ctrl_type}: killed {killed} LSP child process(es)"
                );
            }
        }
        1
    } else {
        0
    }
}

#[cfg(windows)]
#[link(name = "Kernel32")]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

#[cfg(not(unix))]
pub(crate) fn install_signal_handler(
    bg_registries: Vec<BgTaskRegistry>,
    lsp_children: LspChildRegistry,
) {
    #[cfg(windows)]
    {
        let _ = WINDOWS_SIGNAL_REGISTRIES.set((bg_registries, lsp_children));
        // SAFETY: registers a process-global console-control callback. The
        // callback only uses cloneable registries stored in OnceLock.
        let ok = unsafe { SetConsoleCtrlHandler(Some(windows_console_handler), 1) };
        if ok == 0 {
            tracing::error!("failed to install Windows console control handler");
        }
    }

    #[cfg(not(windows))]
    {
        let _ = (bg_registries, lsp_children);
    }
}
