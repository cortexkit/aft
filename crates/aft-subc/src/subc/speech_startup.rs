use std::{path::Path, sync::Arc, time::Instant};

use parking_lot::{Condvar, Mutex};
use tokio::{runtime::Handle, sync::Notify};

use super::readiness;
use crate::{gh_shim_relay::GhRelay, gh_shim_speech::service};

enum State {
    Starting,
    Ready(Arc<service::Service>, Option<service::RuntimeGuard>),
    Unavailable,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    updated: Notify,
}

impl Shared {
    fn new(state: State) -> Self {
        Self {
            state: Mutex::new(state),
            changed: Condvar::new(),
            updated: Notify::new(),
        }
    }

    fn notify(&self) {
        self.changed.notify_all();
        self.updated.notify_waiters();
    }

    fn settle_start(&self, settled: State) {
        let mut current = self.state.lock();
        if matches!(*current, State::Starting) {
            *current = settled;
            drop(current);
            self.notify();
        }
    }
}

#[derive(Clone)]
pub(super) struct Readiness {
    shared: Arc<Shared>,
    generation: Arc<str>,
    #[cfg(test)]
    wait_started: Option<Arc<tokio::sync::Notify>>,
}

impl Readiness {
    #[cfg(test)]
    pub(super) fn from_started_service_for_test(service: Arc<service::Service>) -> Self {
        let generation = service.generation().into();
        Self {
            shared: Arc::new(Shared::new(State::Ready(service, None))),
            generation,
            wait_started: None,
        }
    }

    pub(super) fn generation(&self) -> &str {
        &self.generation
    }

    pub(super) fn snapshot(&self) -> (Option<Arc<service::Service>>, bool) {
        match &*self.shared.state.lock() {
            State::Starting => (None, true),
            State::Ready(service, _) => (Some(service.clone()), false),
            State::Unavailable => (None, false),
        }
    }

    pub(super) async fn service(&self) -> Option<Arc<service::Service>> {
        loop {
            let update = self.shared.updated.notified();
            tokio::pin!(update);
            update.as_mut().enable();
            let (service, starting) = self.snapshot();
            if !starting {
                return service;
            }
            update.await;
        }
    }

    fn ready_for_launch(&self, launch_deadline: Instant) -> bool {
        let mut state = self.shared.state.lock();
        if !matches!(*state, State::Starting) {
            return matches!(*state, State::Ready(..));
        }
        let now = Instant::now();
        let deadline = now + launch_deadline.saturating_duration_since(now) / 2;
        if deadline == now {
            return false;
        }
        #[cfg(test)]
        if let Some(wait_started) = &self.wait_started {
            wait_started.notify_one();
        }
        // The launch worker's deadline must hold even if the frame loop cannot
        // drive Tokio timers. The other half stays available for process spawn.
        while matches!(*state, State::Starting) {
            if self
                .shared
                .changed
                .wait_until(&mut state, deadline)
                .timed_out()
            {
                return false;
            }
        }
        matches!(*state, State::Ready(..)) && Instant::now() < deadline
    }
}

pub(super) struct Startup {
    shared: Arc<Shared>,
    retain: bool,
}

impl Startup {
    pub(super) fn retain_until_process_exit(&mut self) {
        self.retain = true;
    }

    pub(super) fn retire(&self) {
        let previous = std::mem::replace(&mut *self.shared.state.lock(), State::Unavailable);
        self.shared.notify();
        if let State::Ready(_, Some(guard)) = previous {
            if self.retain {
                guard.retain_until_process_exit();
            }
            guard.retire();
        }
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        self.retire();
    }
}

pub(super) fn readiness(control: &Arc<readiness::DaemonControl>) -> (Startup, Readiness) {
    let shared = Arc::new(Shared::new(State::Starting));
    let ready = Readiness {
        shared: shared.clone(),
        generation: format!("{:p}", Arc::as_ptr(control)).into(),
        #[cfg(test)]
        wait_started: None,
    };
    (
        Startup {
            shared,
            retain: false,
        },
        ready,
    )
}

impl Startup {
    pub(super) fn start(
        &self,
        storage_dir: &Path,
        relay: &Arc<GhRelay>,
        control: &Arc<readiness::DaemonControl>,
        end_notice: service::EndNotice,
        #[cfg(test)] before_open: Option<Box<dyn FnOnce() + Send>>,
    ) -> Option<std::thread::JoinHandle<()>> {
        let shared = self.shared.clone();
        let storage_dir = storage_dir.to_path_buf();
        let relay = relay.clone();
        let generation = format!("{:p}", Arc::as_ptr(control));
        let describe_supported = control.advertises(subc_protocol::scope::SCOPE_DESCRIBE_OP);
        let speech_control = Arc::downgrade(control);
        let runtime = Handle::current();
        match std::thread::Builder::new()
            .name("aft-speech-startup".into())
            .spawn(move || {
                let _completion = CompleteOnExit(&shared);
                if !matches!(*shared.state.lock(), State::Starting) {
                    return;
                }
                #[cfg(test)]
                if let Some(before_open) = before_open {
                    before_open();
                }
                let _entered = runtime.enter();
                let service = service::start_with_end_notice(
                    &storage_dir,
                    &relay,
                    Arc::new(move |scope| {
                        let control = speech_control.upgrade();
                        Box::pin(async move {
                            control
                                .ok_or_else(|| {
                                    readiness::ControlError::ConnectionClosed.to_string()
                                })?
                                .describe(&scope)
                                .await
                                .map_err(|error| error.to_string())
                        })
                    }),
                    generation,
                    describe_supported,
                    end_notice,
                );
                let guard = service.runtime_guard();
                shared.settle_start(State::Ready(service, Some(guard)));
            }) {
            Ok(worker) => Some(worker),
            Err(error) => {
                log::warn!("speech authority initialization unavailable: {error}");
                self.shared.settle_start(State::Unavailable);
                None
            }
        }
    }
}

struct CompleteOnExit<'a>(&'a Shared);

impl Drop for CompleteOnExit<'_> {
    fn drop(&mut self) {
        self.0.settle_start(State::Unavailable);
    }
}

#[derive(Clone)]
pub(super) struct Launch {
    pub(super) seed: service::LaunchSeed,
    pub(super) readiness: Option<Readiness>,
}

pub(super) fn with_launch<T>(
    launch: Option<Launch>,
    storage: &Path,
    deadline: Option<Instant>,
    run: impl FnOnce() -> T,
) -> T {
    let Some(Launch { seed, readiness }) = launch else {
        return service::with_launch(None, storage, run);
    };
    let ready = readiness.as_ref().is_none_or(|readiness| match deadline {
        Some(deadline) => readiness.ready_for_launch(deadline),
        None => readiness.snapshot().0.is_some(),
    });
    if ready {
        service::with_launch(Some(seed), storage, run)
    } else {
        service::with_launch_service(Some(seed), None, run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh_shim_speech::{model::LaunchAuthority, test_bridge::speech_for_ticket};
    use aft_engine::gh_shim_ticket::PendingTicket;
    use std::{path::PathBuf, time::Duration};
    use subc_protocol::scope::{ScopeAttributes, ScopeKind, ScopeStamp};
    use tokio::sync::mpsc;

    async fn blocked_start(
        storage: &Path,
    ) -> (
        Startup,
        Readiness,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        let (writer, _frames) = mpsc::channel(8);
        let control = Arc::new(readiness::DaemonControl::new(
            writer,
            Arc::new(crate::subc::DispatchPathMetrics::new()),
            subc_protocol::PROTOCOL_VERSION,
            vec![],
            vec![],
            Default::default(),
            2,
        ));
        let (startup, ready) = readiness(&control);
        let relay = GhRelay::new(storage.join("unused-connection.json"));
        let (at_open, opening) = tokio::sync::oneshot::channel();
        let (release, stay_blocked) = std::sync::mpsc::channel::<()>();
        let worker = startup
            .start(
                storage,
                &relay,
                &control,
                Arc::new(|_| {}),
                Some(Box::new(move || {
                    at_open.send(()).unwrap();
                    let _ = stay_blocked.recv();
                })),
            )
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), opening)
            .await
            .unwrap()
            .unwrap();
        (startup, ready, release, worker)
    }

    fn launch(
        storage: PathBuf,
        session: &'static str,
        readiness: Readiness,
        launch_window: Duration,
    ) -> PendingTicket {
        let stamp = ScopeStamp::new(
            subc_protocol::Principal::Reserved {
                module_id: "prefrontal".into(),
            },
            "speech-launch",
            1,
            ScopeKind::Head,
        )
        .with_attributes(
            ScopeAttributes::new()
                .with_agent_id(Some("fixture".into()))
                .with_delegates(true),
        )
        .with_owner_authorized(true);
        let seed = service::LaunchSeed {
            coauthor_agent: None,
            launch: LaunchAuthority::classic(stamp.clone(), None),
            lifecycle: Some(stamp.clone()),
            session: session.into(),
            harness: "fixture".into(),
            project_root: storage.to_string_lossy().into_owned(),
        };
        let deadline = Instant::now() + launch_window;
        with_launch(
            Some(Launch {
                seed,
                readiness: Some(readiness),
            }),
            &storage,
            Some(deadline),
            || PendingTicket::issue(session, &storage.to_string_lossy()),
        )
    }

    #[tokio::test]
    async fn launch_waiting_during_startup_captures_speech_once_ready() {
        let storage = tempfile::tempdir().unwrap();
        let (_startup, mut ready, release, _worker) = blocked_start(storage.path()).await;
        let waiting = Arc::new(Notify::new());
        ready.wait_started = Some(waiting.clone());
        let path = storage.path().into();
        let launch = tokio::task::spawn_blocking(move || {
            launch(path, "speech-launch-waits", ready, Duration::from_secs(20))
        });

        tokio::time::timeout(Duration::from_secs(5), waiting.notified())
            .await
            .unwrap();
        drop(release);
        let ticket = launch.await.unwrap();
        assert!(speech_for_ticket(ticket.value().unwrap()).is_some());
    }

    #[tokio::test]
    async fn launch_that_cannot_wait_for_startup_proceeds_without_speech_capture() {
        let storage = tempfile::tempdir().unwrap();
        let (_startup, ready, release, _worker) = blocked_start(storage.path()).await;
        let (finished, completion) = std::sync::mpsc::channel();
        let path = storage.path().into();
        let launch_ready = ready.clone();
        let launch_thread = std::thread::spawn(move || {
            let ticket = launch(
                path,
                "speech-launch-expires",
                launch_ready,
                Duration::from_millis(200),
            );
            let _ = finished.send(ticket);
        });

        // Keep the current-thread runtime from driving timers. The launch
        // deadline still has to expire on the independent launch thread.
        let ticket = completion.recv_timeout(Duration::from_secs(5)).unwrap();
        launch_thread.join().unwrap();
        let ticket = ticket.value().unwrap();
        assert!(speech_for_ticket(ticket).is_none());
        drop(release);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), ready.service())
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            speech_for_ticket(ticket).is_none(),
            "a late service must not attach authority to a command already launched"
        );
    }

    #[tokio::test]
    async fn retired_startup_does_not_remove_successor_launch_capture() {
        let storage = tempfile::tempdir().unwrap();
        let (stale, _, release_stale, stale_worker) = blocked_start(storage.path()).await;
        stale.retire();
        let (_successor, ready, release_successor, successor_worker) =
            blocked_start(storage.path()).await;
        drop(release_successor);
        tokio::time::timeout(Duration::from_secs(5), ready.service())
            .await
            .unwrap()
            .unwrap();
        successor_worker.join().unwrap();
        let before = launch(
            storage.path().into(),
            "before-stale-startup",
            ready.clone(),
            Duration::from_secs(1),
        );
        assert!(speech_for_ticket(before.value().unwrap()).is_some());

        drop(release_stale);
        stale_worker.join().unwrap();

        let after = launch(
            storage.path().into(),
            "after-stale-startup",
            ready,
            Duration::from_secs(1),
        );
        assert!(
            speech_for_ticket(after.value().unwrap()).is_some(),
            "late startup removed the live connection's launch capture"
        );
    }
}
