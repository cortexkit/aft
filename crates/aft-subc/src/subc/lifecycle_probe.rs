//! Lifecycle milestones and rendezvous for supervised daemon tests.

use super::{drain, mpsc, oneshot, RouteChannel, StdMutex, SubcTestHealthRollupProbe};
use super::{
    run_subc_mode_inner, AppContext, Arc, DispatchFn, Executor, Path, PathBuf, SubcError,
    MAX_FRAME_BODY_LEN,
};

/// Lifecycle milestones emitted only by the dedicated subc integration-test runner.
///
/// Production entry points never install a probe. Tests may also arm a one-shot
/// turn-boundary rendezvous to arrange queued work without scheduling delays.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubcLifecycleEvent {
    AttachDecision {
        attempt: u32,
        will_retry: bool,
    },
    #[cfg(feature = "test-hooks")]
    SpeechPostingReady,
    #[cfg(feature = "test-hooks")]
    SpeechPostingUnavailable,
    RouteDetached {
        route_channel: u16,
        route_epoch: u32,
        session_id: String,
    },
    ReliableCompletionRetained {
        task_id: String,
        session_id: String,
    },
    ReliableCompletionReplayed {
        route_channel: u16,
        route_epoch: u32,
        task_id: String,
        session_id: String,
    },
    ReliablePushTurnHeld,
    RouteBindCompletionQueued {
        corr: u64,
    },
    RouteBindAckQueued {
        corr: u64,
        reliable_push_batches: u64,
    },
    /// One drain census, exactly as logged: `held` is the line's `held` figure
    /// (on the `released` line it excludes the self-detaching bash waits),
    /// and `counts` breaks every route-held request down by kind.
    DrainCensus {
        phase: String,
        held: usize,
        counts: Vec<(String, usize)>,
        line: String,
    },
    /// A foreground bash call reached its wait loop and published the detach
    /// target the drain uses to answer it, so its census kind is no longer
    /// `bash:spawning`. `phase` is the census label (`bash:wait`,
    /// `bash:block` or `bash:foreground`).
    BashForegroundWait {
        route_channel: u16,
        route_epoch: u32,
        corr: u64,
        phase: String,
    },
    /// Input capture and dispatch finished; the command's ordinary wait loop
    /// now owns the detach target, rather than the startup capture waiter.
    BashCommandWaitReady {
        route_channel: u16,
        route_epoch: u32,
        corr: u64,
    },
}

/// Test-only observer and rendezvous for the frame-loop lifecycle.
#[doc(hidden)]
#[derive(Clone)]
pub struct SubcTestLifecycleProbe {
    pub(super) events_tx: mpsc::UnboundedSender<SubcLifecycleEvent>,
    #[cfg(feature = "test-hooks")]
    pub(super) observe_speech_startup: bool,
    bind_priority: Arc<StdMutex<Option<RouteBindPriorityProbe>>>,
    ack_queue_corr: Option<u64>,
    pub(super) health_rollup: Option<SubcTestHealthRollupProbe>,
}

struct RouteBindPriorityProbe {
    corr: u64,
    reliable_push_batches: u64,
    batches_at_arrival: Option<u64>,
    release_turn: Option<oneshot::Receiver<()>>,
}

impl SubcTestLifecycleProbe {
    #[doc(hidden)]
    pub fn new(events_tx: mpsc::UnboundedSender<SubcLifecycleEvent>) -> Self {
        Self {
            events_tx,
            #[cfg(feature = "test-hooks")]
            observe_speech_startup: false,
            bind_priority: Arc::new(StdMutex::new(None)),
            ack_queue_corr: None,
            health_rollup: None,
        }
    }

    /// Observe one bind's queued ACK without changing other lifecycle observers.
    #[doc(hidden)]
    pub fn with_bind_ack_queue_for_test(mut self, corr: u64) -> Self {
        self.ack_queue_corr = Some(corr);
        self
    }

    /// Hold the next turn that drains reliable pushes at its end. Releasing the
    /// returned sender lets the next turn see work queued during the rendezvous.
    #[doc(hidden)]
    pub fn hold_reliable_push_turn_for_test(&self, corr: u64) -> oneshot::Sender<()> {
        let (release_tx, release_rx) = oneshot::channel();
        *self.bind_priority.lock().expect("bind priority probe lock") =
            Some(RouteBindPriorityProbe {
                corr,
                reliable_push_batches: 0,
                batches_at_arrival: None,
                release_turn: Some(release_rx),
            });
        release_tx
    }

    pub(super) fn reliable_push_batch_drained(&self, processed: usize) {
        if processed > 0 {
            if let Some(priority) = self
                .bind_priority
                .lock()
                .expect("bind priority probe lock")
                .as_mut()
            {
                priority.reliable_push_batches += 1;
            }
        }
    }

    pub(super) async fn hold_reliable_push_turn(&self) {
        let release = self
            .bind_priority
            .lock()
            .expect("bind priority probe lock")
            .as_mut()
            .filter(|priority| priority.reliable_push_batches > 0)
            .and_then(|priority| priority.release_turn.take());
        if let Some(release) = release {
            let _ = self
                .events_tx
                .send(SubcLifecycleEvent::ReliablePushTurnHeld);
            let _ = release.await;
        }
    }

    pub(super) fn route_bind_completion_queued(&self, corr: u64) {
        let mut guard = self.bind_priority.lock().expect("bind priority probe lock");
        if let Some(priority) = guard.as_mut().filter(|priority| priority.corr == corr) {
            priority.batches_at_arrival = Some(priority.reliable_push_batches);
            let _ = self
                .events_tx
                .send(SubcLifecycleEvent::RouteBindCompletionQueued { corr });
        }
    }

    pub(super) fn route_bind_ack_queued(&self, corr: u64) {
        let guard = self.bind_priority.lock().expect("bind priority probe lock");
        let reliable_push_batches =
            if let Some(priority) = guard.as_ref().filter(|priority| priority.corr == corr) {
                let batches_at_arrival = priority
                    .batches_at_arrival
                    .expect("bind completion arrival observed");
                priority.reliable_push_batches - batches_at_arrival
            } else if self.ack_queue_corr == Some(corr) {
                0
            } else {
                return;
            };
        let _ = self.events_tx.send(SubcLifecycleEvent::RouteBindAckQueued {
            corr,
            reliable_push_batches,
        });
    }

    pub(super) fn attach_decision(&self, attempt: u32, will_retry: bool) {
        let _ = self.events_tx.send(SubcLifecycleEvent::AttachDecision {
            attempt,
            will_retry,
        });
    }

    pub(super) fn route_detached(&self, route: RouteChannel, session_id: &str) {
        let _ = self.events_tx.send(SubcLifecycleEvent::RouteDetached {
            route_channel: route.channel,
            route_epoch: route.epoch,
            session_id: session_id.to_string(),
        });
    }

    pub(super) fn drain_census(&self, phase: &str, census: &drain::HeldRequestCensus, line: &str) {
        let _ = self.events_tx.send(SubcLifecycleEvent::DrainCensus {
            phase: phase.to_string(),
            held: census.held(phase),
            counts: census.counts(),
            line: line.to_string(),
        });
    }

    pub(super) fn bash_foreground_wait(&self, route: RouteChannel, corr: u64, phase: &str) {
        let _ = self.events_tx.send(SubcLifecycleEvent::BashForegroundWait {
            route_channel: route.channel,
            route_epoch: route.epoch,
            corr,
            phase: phase.to_string(),
        });
    }

    pub(super) fn bash_command_wait_ready(&self, route: RouteChannel, corr: u64) {
        let _ = self
            .events_tx
            .send(SubcLifecycleEvent::BashCommandWaitReady {
                route_channel: route.channel,
                route_epoch: route.epoch,
                corr,
            });
    }

    pub(super) fn reliable_completion_retained(&self, task_id: &str, session_id: &str) {
        let _ = self
            .events_tx
            .send(SubcLifecycleEvent::ReliableCompletionRetained {
                task_id: task_id.to_string(),
                session_id: session_id.to_string(),
            });
    }

    pub(super) fn reliable_completion_replayed(
        &self,
        route: RouteChannel,
        task_id: &str,
        session_id: &str,
    ) {
        let _ = self
            .events_tx
            .send(SubcLifecycleEvent::ReliableCompletionReplayed {
                route_channel: route.channel,
                route_epoch: route.epoch,
                task_id: task_id.to_string(),
                session_id: session_id.to_string(),
            });
    }
}

/// Observe lifecycle milestones without having to enable native-command passthrough.
#[doc(hidden)]
pub fn run_subc_mode_for_test_with_lifecycle_probe(
    connection_file_path: &Path,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    dispatch: DispatchFn,
    user_config_path: Option<PathBuf>,
    lifecycle_probe: SubcTestLifecycleProbe,
    allow_native_passthrough: bool,
) -> Result<(), SubcError> {
    if !allow_native_passthrough {
        super::lower_hooks::register();
        super::perf_sweep::initialize();
        return super::task_scope_runtime::run_subc_mode_with_probe(
            connection_file_path,
            ctx,
            executor,
            dispatch,
            user_config_path,
            Some(lifecycle_probe),
            None,
        );
    }
    run_subc_mode_inner(
        connection_file_path,
        ctx,
        executor,
        dispatch,
        user_config_path,
        true,
        MAX_FRAME_BODY_LEN as usize,
        Some(lifecycle_probe),
        None,
    )
}

#[cfg(feature = "test-hooks")]
impl SubcTestLifecycleProbe {
    #[doc(hidden)]
    pub fn with_speech_startup(mut self) -> Self {
        self.observe_speech_startup = true;
        self
    }

    pub(super) fn observe_speech_startup(&self, readiness: super::speech_startup::Readiness) {
        if !self.observe_speech_startup {
            return;
        }
        let events_tx = self.events_tx.clone();
        tokio::spawn(async move {
            let event = if readiness.service().await.is_some() {
                SubcLifecycleEvent::SpeechPostingReady
            } else {
                SubcLifecycleEvent::SpeechPostingUnavailable
            };
            let _ = events_tx.send(event);
        });
    }
}
