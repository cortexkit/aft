use crate::lsp::child_registry::LspChildRegistry;
use aft_base::clock_pass::{ClearRunning, Pass};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

pub(super) struct OrphanedChildrenProbe(Instant);

impl OrphanedChildrenProbe {
    pub(super) fn new() -> Self {
        Self(Instant::now())
    }

    pub(super) fn request(&mut self, registry: LspChildRegistry) -> bool {
        static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
        let now = Instant::now();
        if now < self.0 || !registry.has_children_without_waiting() {
            return false;
        }
        let Some(running) = ClearRunning::acquire(&IN_FLIGHT) else {
            return false;
        };
        self.0 = now + Duration::from_secs(5);
        let spawned = std::thread::Builder::new()
            .name("aft-lsp-child-reap".to_owned())
            .spawn(move || {
                let _running = running;
                let reaped = registry.reap_children_with_gone_cwd_or_reclaimed_root();
                if reaped > 0 {
                    log::warn!("subc attach: reaped {reaped} orphaned LSP child process group(s)");
                }
                Pass::LspOrphans.succeeded(SystemTime::now());
            });
        if let Err(error) = &spawned {
            Pass::LspOrphans.failed(format_args!("could not start the probe: {error}"));
        }
        spawned.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn idle_maintenance_skips_empty_lsp_child_registry() {
        let mut probe = OrphanedChildrenProbe::new();
        let registry = LspChildRegistry::default();
        for _ in 0..40 {
            assert!(!probe.request(registry.clone()));
            tokio::time::advance(Duration::from_millis(250)).await;
        }
    }
}
