use super::*;

pub(super) enum RustCheckBarrier {
    Pending { id: RequestId, deadline: Instant },
    Failed,
}

impl RustCheckBarrier {
    pub(super) fn check_state(&self, now: Instant) -> RustCheckState {
        match self {
            Self::Pending { deadline, .. } if now < *deadline => RustCheckState::Running,
            _ => RustCheckState::Unreported,
        }
    }
}

pub(super) fn is_worker_reply(response: &JsonRpcResponse) -> bool {
    // rust-analyzer can answer from the main thread before its VFS is ready.
    // That shortcut returns an empty string; the Worker handler always prints
    // a workspace header, even with no workspace or document.
    response.error.is_none()
        && response
            .result
            .as_ref()
            .and_then(Value::as_str)
            .is_some_and(|status| !status.is_empty())
}

impl LspClient {
    pub(super) fn start_rust_check_barrier(&mut self) {
        self.discard_rust_check_barrier();
        self.rust_flycheck_finished_at = None;
        self.rust_check_barrier = Some(RustCheckBarrier::Failed);
        if self.watched_stale || self.ensure_can_send().is_err() {
            return;
        }

        // The flycheck END is sent on rust-analyzer's main thread before it
        // queues any remaining publishes. analyzerStatus without a document
        // does no file analysis and uses that same Worker queue. Its reply
        // returns through the main loop, unlike publishes, which send directly.
        // Multiple workers can still finish out of order, so settle after the reply.
        let id = RequestId::Int(self.next_id.fetch_add(1, Ordering::Relaxed));
        let request = Request::new(id.clone(), "rust-analyzer/analyzerStatus", Some(json!({})));
        let Ok(payload) = serde_json::to_string(&request) else {
            return;
        };
        let Ok(mut pending) = self.lock_pending() else {
            return;
        };
        pending.insert(id.clone(), PendingResponse::RustCheckBarrier);
        drop(pending);
        if self.writer.enqueue_bounded(payload) {
            #[cfg(feature = "test-hooks")]
            super::super::completed_rust_check::trace::record(
                &self.root,
                format_args!("flycheck barrier queued id={id:?}"),
            );
            self.rust_check_barrier = Some(RustCheckBarrier::Pending {
                id,
                deadline: Instant::now() + INTERACTIVE_REQUEST_TIMEOUT,
            });
        } else {
            #[cfg(feature = "test-hooks")]
            super::super::completed_rust_check::trace::record(
                &self.root,
                format_args!("flycheck barrier enqueue timed out id={id:?}"),
            );
            self.remove_pending(&id);
        }
    }

    pub(in crate::lsp) fn finish_rust_check_barrier(
        &mut self,
        id: &RequestId,
        success: bool,
        received_at: Instant,
    ) {
        let Some(RustCheckBarrier::Pending {
            id: expected,
            deadline,
        }) = &self.rust_check_barrier
        else {
            return;
        };
        if expected != id {
            return;
        }
        #[cfg(feature = "test-hooks")]
        super::super::completed_rust_check::trace::record(
            &self.root,
            format_args!(
                "flycheck barrier reply id={id:?} success={success} timely={}",
                received_at <= *deadline
            ),
        );
        if success && received_at <= *deadline {
            self.rust_check_barrier = None;
            self.rust_flycheck_finished_at = Some(Instant::now());
        } else {
            self.rust_check_barrier = Some(RustCheckBarrier::Failed);
        }
    }

    pub(super) fn discard_rust_check_barrier(&mut self) {
        if let Some(RustCheckBarrier::Pending { id, .. }) = self.rust_check_barrier.take() {
            self.remove_pending(&id);
        }
    }

    pub(in crate::lsp) fn rust_check_barrier_deadline(&self) -> Option<Instant> {
        match &self.rust_check_barrier {
            Some(RustCheckBarrier::Pending { deadline, .. }) => Some(*deadline),
            _ => None,
        }
    }

    pub(in crate::lsp) fn expire_rust_check_barrier(&mut self, now: Instant) {
        if self
            .rust_check_barrier_deadline()
            .is_some_and(|deadline| now >= deadline)
        {
            #[cfg(feature = "test-hooks")]
            super::super::completed_rust_check::trace::record(
                &self.root,
                format_args!("flycheck barrier expired"),
            );
            self.discard_rust_check_barrier();
            self.rust_check_barrier = Some(RustCheckBarrier::Failed);
        }
    }

    #[cfg(any(test, all(unix, feature = "test-support")))]
    pub(in crate::lsp) fn complete_rust_check_barrier_for_test(&mut self) {
        self.discard_rust_check_barrier();
        self.rust_flycheck_finished_at = Some(Instant::now());
    }
}
