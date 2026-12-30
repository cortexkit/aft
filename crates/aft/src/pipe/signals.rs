use crate::startup::exit_after_log_flush;
use aft::bash_background::BgTaskRegistry;
use aft::lsp::child_registry::LspChildRegistry;

pub(super) fn install_signal_handler(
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
            // Detach background jobs before exit so they can be recovered later.
            for registry in &bg_registries {
                registry.detach();
            }
            // process::exit skips normal LSP shutdown. Stop children here so
            // they are not orphaned when the test process stops.
            let killed = lsp_children.kill_all();
            if killed > 0 {
                aft::slog_info!("signal {}: killed {} LSP child process(es)", signal, killed);
            }
            aft::ort_lifecycle::exit_process(exit_after_log_flush(128 + signal));
        }
    });
}
