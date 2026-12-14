use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use super::AppContext;
use crate::config::Config;
use crate::inspect::{
    InspectCategory, InspectSnapshot, JobScope, Tier2ExternalGates, Tier2TriggerReason,
};

pub(super) fn enabled(config: &Config) -> bool {
    config.inspect.enabled && config.inspect.category_enabled(InspectCategory::Todos)
}

impl AppContext {
    /// Refresh the status bar's TODO count. More expensive analyses such as
    /// dead code and duplicates still require an explicit `aft_inspect` call.
    #[doc(hidden)]
    pub fn tick_tier2_refresh_scheduler_at(
        &self,
        now: Instant,
        changed_path_count: usize,
    ) -> Option<Tier2TriggerReason> {
        let manager = &self.inspect_manager;
        let generation = self.configure_generation();
        let config = self.config();
        let can_write = self.inspect_writer()
            && self.heavy_root_work_allowed()
            && manager.automatic_tier2_refresh_allowed()
            && enabled(&config);
        let in_flight = manager.tier2_any_in_flight();
        let gates = || Tier2ExternalGates {
            semantic_cold_seed_active: self.semantic_cold_seed_active(),
        };
        {
            let mut scheduler = self.tier2_refresh_scheduler.lock();
            if changed_path_count > 0 {
                scheduler.record_changes(now, changed_path_count);
            }
            let gates = gates();
            if scheduler
                .refresh_reason(now, can_write, in_flight, gates)
                .is_none()
            {
                let blocked =
                    scheduler.take_overdue_dispatch_block(now, can_write, in_flight, gates);
                drop(scheduler);
                if let Some(block) = blocked {
                    crate::slog_info!(
                        "todos refresh deadline passed without dispatch: blocked_by={}, pending_paths={}",
                        block.as_str(),
                        self.pending_tier2_paths.try_lock()
                            .map(|paths| paths.len().to_string())
                            .unwrap_or_else(|| "busy".to_string())
                    );
                }
                return None;
            }
        }

        // Skip file listing if the context no longer owns the project root.
        // Listing can walk the repository, so build it outside both locks.
        self.run_if_subc_bound_generation(generation, || ())?;
        let snapshot = self.tier2_refresh_snapshot(config)?;
        let inventory = crate::inspect::inventory::for_background_job(&snapshot.project_root);
        self.run_if_subc_bound_generation(generation, || {
            let mut scheduler = self.tier2_refresh_scheduler.lock();
            let can_write = self.inspect_writer()
                && self.heavy_root_work_allowed.load(Ordering::SeqCst)
                && manager.automatic_tier2_refresh_enabled();
            let reason =
                scheduler.refresh_reason(now, can_write, manager.tier2_any_in_flight(), gates())?;
            let _inventory = inventory.install();
            let scope = JobScope::for_project(snapshot.project_root.clone());
            match manager.submit_background(snapshot, InspectCategory::Todos, scope) {
                Ok(_) => {
                    scheduler.record_scan_start(now, reason);
                    crate::slog_info!("todos refresh scheduled: reason={}", reason.as_str());
                    Some(reason)
                }
                Err(error) => {
                    crate::slog_info!("todos refresh not scheduled: {}", error);
                    None
                }
            }
        })?
    }

    pub(super) fn tier2_refresh_snapshot(&self, config: Arc<Config>) -> Option<InspectSnapshot> {
        self.harness_opt()?;
        let root = config
            .project_root
            .clone()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        // Match the root used to look up completions, without Windows's `\\?\` prefix.
        let project_root = crate::path_identity::canonicalize_normalized(&root);
        Some(InspectSnapshot::new_with_capabilities(
            project_root,
            self.inspect_dir(),
            config,
            self.symbol_cache(),
            self.inspect_writer(),
            self.callgraph_writer(),
        ))
    }
}
