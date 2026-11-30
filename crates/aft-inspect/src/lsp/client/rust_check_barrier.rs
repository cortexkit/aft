use super::*;

/// How soon a status request that found the writer's one-slot queue full is
/// offered again. Each event drain retries it; this only bounds the wait when
/// no other event arrives.
const BARRIER_ENQUEUE_RETRY: Duration = Duration::from_millis(10);

pub(super) enum RustCheckBarrier {
    /// Built but not yet queued: the writer's one slot was taken. Retried on
    /// each event drain, without waiting under the manager lock, until the
    /// deadline.
    Unsent {
        id: RequestId,
        payload: String,
        deadline: Instant,
    },
    Pending {
        id: RequestId,
        deadline: Instant,
    },
    Failed,
}

impl RustCheckBarrier {
    pub(super) fn check_state(&self, now: Instant) -> RustCheckState {
        match self {
            Self::Unsent { deadline, .. } | Self::Pending { deadline, .. } if now < *deadline => {
                RustCheckState::Running
            }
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
    /// Ask for the status reply that lets the check that just ended settle.
    pub(super) fn start_rust_check_barrier(&mut self) {
        self.rust_check_barrier_retried = false;
        self.send_rust_check_barrier();
    }

    /// After the status request for the latest check failed or timed out on
    /// a server that has nothing else owed or running, ask once more instead
    /// of starting another check: every publish queued before the first
    /// request was also queued before this one. Returns whether it did.
    pub(super) fn retry_failed_rust_check_barrier(&mut self) -> bool {
        if self.rust_check_barrier_retried
            || !matches!(self.rust_check_barrier, Some(RustCheckBarrier::Failed))
            || self.rust_save.is_some()
            || self.rust_workspace_check_owed_since.is_some()
            || !self.rust_flycheck_running.is_empty()
            || self.rust_flycheck_lost
            || self.rust_completed_check_begin.is_none()
        {
            return false;
        }
        #[cfg(feature = "test-hooks")]
        super::super::completed_rust_check::trace::record(
            &self.root,
            format_args!("flycheck barrier retried"),
        );
        self.rust_check_barrier_retried = true;
        self.send_rust_check_barrier();
        true
    }

    fn send_rust_check_barrier(&mut self) {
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
        self.rust_check_barrier = Some(RustCheckBarrier::Unsent {
            id,
            payload,
            deadline: Instant::now() + INTERACTIVE_REQUEST_TIMEOUT,
        });
        self.send_unsent_rust_check_barrier();
    }

    /// Offer an unsent status request to the writer without waiting. A full
    /// slot means another frame is being written, not that the server is
    /// silent, so it neither fails the barrier nor marks the server
    /// unresponsive; the next drain offers it again.
    fn send_unsent_rust_check_barrier(&mut self) {
        if !matches!(
            self.rust_check_barrier,
            Some(RustCheckBarrier::Unsent { .. })
        ) {
            return;
        }
        let Some(RustCheckBarrier::Unsent {
            id,
            payload,
            deadline,
        }) = self.rust_check_barrier.take()
        else {
            return;
        };
        self.rust_check_barrier = Some(RustCheckBarrier::Failed);
        if self.watched_stale || self.ensure_can_send().is_err() {
            return;
        }
        let Ok(mut pending) = self.lock_pending() else {
            return;
        };
        pending.insert(id.clone(), PendingResponse::RustCheckBarrier);
        drop(pending);
        match self.writer.try_enqueue(payload) {
            Ok(()) => {
                #[cfg(feature = "test-hooks")]
                super::super::completed_rust_check::trace::record(
                    &self.root,
                    format_args!("flycheck barrier queued id={id:?}"),
                );
                self.rust_check_barrier = Some(RustCheckBarrier::Pending { id, deadline });
            }
            Err(payload) => {
                #[cfg(feature = "test-hooks")]
                super::super::completed_rust_check::trace::record(
                    &self.root,
                    format_args!("flycheck barrier waiting for the writer id={id:?}"),
                );
                self.remove_pending(&id);
                self.rust_check_barrier = Some(RustCheckBarrier::Unsent {
                    id,
                    payload,
                    deadline,
                });
            }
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

    /// When the barrier state can next change with no reply: the reply
    /// deadline, or for an unsent request the next offer to the writer.
    pub(in crate::lsp) fn rust_check_barrier_deadline(&self) -> Option<Instant> {
        match &self.rust_check_barrier {
            Some(RustCheckBarrier::Pending { deadline, .. }) => Some(*deadline),
            Some(RustCheckBarrier::Unsent { deadline, .. }) => {
                Some((Instant::now() + BARRIER_ENQUEUE_RETRY).min(*deadline))
            }
            _ => None,
        }
    }

    /// Called on every event drain: fail a request whose reply deadline has
    /// passed, or else offer an unsent one to the writer again.
    pub(in crate::lsp) fn advance_rust_check_barrier(&mut self, now: Instant) {
        let deadline = match &self.rust_check_barrier {
            Some(
                RustCheckBarrier::Pending { deadline, .. }
                | RustCheckBarrier::Unsent { deadline, .. },
            ) => *deadline,
            _ => return,
        };
        if now < deadline {
            self.send_unsent_rust_check_barrier();
            return;
        }
        #[cfg(feature = "test-hooks")]
        super::super::completed_rust_check::trace::record(
            &self.root,
            format_args!("flycheck barrier expired"),
        );
        self.discard_rust_check_barrier();
        self.rust_check_barrier = Some(RustCheckBarrier::Failed);
    }

    #[cfg(any(test, all(unix, feature = "test-support")))]
    pub(in crate::lsp) fn complete_rust_check_barrier_for_test(&mut self) {
        self.discard_rust_check_barrier();
        self.rust_flycheck_finished_at = Some(Instant::now());
    }
}
