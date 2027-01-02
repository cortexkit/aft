use super::{App, AppContext};
use aft_index::data_layer::checkout::SupersededOverlay;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

impl App {
    pub fn set_open_route_count(&self, count: usize) {
        self.open_routes.store(count, Ordering::SeqCst);
    }

    pub fn open_route_count(&self) -> usize {
        self.open_routes.load(Ordering::SeqCst)
    }
}

/// Owned by an installed route that can open meaning search for this actor.
#[doc(hidden)]
#[derive(Debug)]
pub struct MeaningOpenerGuard(Arc<AtomicUsize>);

impl Drop for MeaningOpenerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl AppContext {
    pub fn mark_subc_bound(&self) {
        self.lsp().resume_for_composition();
        self.subc_lifecycle.mark_bound();
        // Idle release holds the lifecycle gate while clearing the pools. Once
        // mark_bound returns, an earlier release has finished and later releases
        // skip this root. Repair even if configure committed before the release.
        if self.database_runtime_state.load(Ordering::Acquire) == 2 {
            // A ready daemon bind can wait for the App slot, but never while
            // holding the epoch mutex needed by the opener.
            let app_slot = self.app.db.lock();
            self.attach_ready_database_pools(&self.database_open.lock(), app_slot);
        }
        self.inspect_manager.resume_root_work();
        if self.rerank_slot.resume() {
            self.reconcile_rerank_backend(&self.config_unpinned());
        }
    }

    pub fn mark_subc_unbound(&self) {
        self.subc_lifecycle
            .mark_unbound(self.configure_generation.as_ref());
        if let Some(checkout) = self.data_checkout.lock().as_ref() {
            checkout.checkpoint_documents_in_background();
        }
        self.rerank_slot.suspend();
        crate::lsp_install::unbind_context(&self.app, self);
        self.repeat_breaker.clear();
        self.symbol_prewarm.forget_calls();
    }

    #[doc(hidden)]
    pub fn checkpoint_documents_on_exit(&self) -> Option<std::sync::mpsc::Receiver<()>> {
        let checkout = self.data_checkout.lock().clone()?;
        checkout.checkpoint_documents_on_exit()
    }

    /// The one wait at AFT's end for what `checkpoint_documents_on_exit` started.
    #[doc(hidden)]
    pub fn wait_for_document_lists(lists: Vec<std::sync::mpsc::Receiver<()>>) {
        crate::data_layer::runtime::DataCheckout::wait_for_document_lists(lists);
    }

    /// Notes that a session called a tool on this root. Waits for nothing.
    pub fn note_tool_call(&self) {
        self.symbol_prewarm.note_call();
    }

    /// Standing ownership exempts a root from idle artifact eviction only. It
    /// does not bypass strict verification, budgets, breaker checks, or leases.
    pub fn set_standing_artifact_exempt(&self, exempt: bool) {
        self.standing_artifact_exempt
            .store(exempt, Ordering::Release);
        self.sync_background_callgraph_refresh();
    }

    pub fn set_worker_only_routes(&self, worker_only: bool) {
        self.worker_only_routes
            .store(worker_only, Ordering::Release);
        self.sync_background_callgraph_refresh();
    }

    pub(crate) fn background_callgraph_refresh_allowed(&self) -> bool {
        !self.worker_only_routes.load(Ordering::Acquire)
            || self.standing_artifact_exempt.load(Ordering::Acquire)
            || self.project_folder_index_held.load(Ordering::Acquire)
    }

    #[doc(hidden)]
    pub fn set_project_folder_index_held(&self, held: bool) {
        self.project_folder_index_held
            .store(held, Ordering::Release);
        self.sync_background_callgraph_refresh();
    }

    fn sync_background_callgraph_refresh(&self) {
        if let Some(checkout) = self.data_checkout.lock().as_ref() {
            checkout.set_background_refresh(self.background_callgraph_refresh_allowed());
        }
        if self.background_callgraph_refresh_allowed() {
            self.symbol_prewarm.release();
        }
    }

    /// Publishes the call-graph files queries resolved since the last
    /// publication, now that no route is left to ask for them.
    pub fn publish_resolved_callgraph(&self) {
        if let Some(checkout) = self.data_checkout.lock().as_ref() {
            checkout.publish_resolved();
        }
    }

    /// Lets go of resolved call-graph files that no refresh can use any more
    /// (see [`Checkout::overlay_superseded`]), if no route is bound: readers
    /// of a bound root would see more edits pending until its next call-graph
    /// query. The check waits for nothing, since the idle reaper calls this
    /// for every unbound root on each sweep; the release runs on its own
    /// thread. True when one was started.
    ///
    /// [`Checkout::overlay_superseded`]: aft_index::data_layer::checkout::Checkout::overlay_superseded
    pub fn release_superseded_overlay_in_background(self: &Arc<Self>) -> bool {
        let superseded = self.subc_unbound_quiesced()
            && self.data_checkout.try_lock().is_some_and(|checkout| {
                checkout
                    .as_ref()
                    .is_some_and(|checkout| checkout.checkout().overlay_superseded())
            });
        if !superseded {
            return false;
        }
        let ctx = Arc::clone(self);
        std::thread::spawn(move || drop(ctx.take_superseded_overlay(|| {})));
        true
    }

    /// Takes the overlay out of the checkout while a rebind waits, so a bound
    /// root never loses one. The caller frees it, after the rebind can go on.
    /// `before_taking` runs between the check and the change; tests use it to
    /// rebind there.
    pub(crate) fn take_superseded_overlay(
        &self,
        before_taking: impl FnOnce(),
    ) -> Option<SupersededOverlay> {
        let checkout = self.data_checkout.lock().clone()?;
        self.subc_lifecycle
            .run_if_unbound(|| {
                before_taking();
                checkout.checkout().take_superseded_overlay()
            })
            .flatten()
    }

    /// Run the idle release again for an evicted root whose filters were kept
    /// because it still held background task records, once the last record
    /// is gone. The idle reaper calls this on every sweep for evicted,
    /// unbound roots: an evicted root is not reaped again, so nothing else
    /// would retry. Returns whether a release was started. Waits on nothing;
    /// a locked task map means "not yet".
    pub fn retry_deferred_idle_release(self: &Arc<Self>) -> bool {
        if !self.filter_release_deferred.load(Ordering::Acquire)
            || self.bash_background.try_has_task_records() != Some(false)
        {
            return false;
        }
        // Cleared before the release starts, so the next sweep does not start
        // a second one; the release sets it again if records came back.
        if !self.filter_release_deferred.swap(false, Ordering::AcqRel) {
            return false;
        }
        self.release_idle_reopenable_resources_in_background();
        true
    }

    #[doc(hidden)]
    pub fn track_meaning_opener(&self) -> MeaningOpenerGuard {
        self.meaning_openers.fetch_add(1, Ordering::AcqRel);
        MeaningOpenerGuard(Arc::clone(&self.meaning_openers))
    }

    #[doc(hidden)]
    pub fn has_meaning_opener(&self) -> bool {
        self.meaning_openers.load(Ordering::Acquire) != 0
    }
}
