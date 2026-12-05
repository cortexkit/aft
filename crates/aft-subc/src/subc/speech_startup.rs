use std::{path::Path, sync::Arc, time::Instant};

use parking_lot::{Condvar, Mutex};
use tokio::{runtime::Handle, sync::Notify};

use super::readiness;
use crate::{gh_shim_relay::GhRelay, gh_shim_speech::service};

mod ends;
pub(super) use ends::EndAdmission;

enum State {
    Starting,
    Ready(Arc<service::Service>, Option<service::RuntimeGuard>),
    Unavailable,
}

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    updated: Notify,
    ends: Mutex<ends::Queue>,
    owner: Arc<service::StartupOwner>,
    #[cfg(test)]
    end_hooks: Mutex<ends::TestHooks>,
}

impl Shared {
    fn new(state: State) -> Self {
        Self {
            state: Mutex::new(state),
            changed: Condvar::new(),
            updated: Notify::new(),
            ends: Mutex::default(),
            owner: service::StartupOwner::new(),
            #[cfg(test)]
            end_hooks: Mutex::default(),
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
pub struct Readiness {
    shared: Arc<Shared>,
    generation: Arc<str>,
    #[cfg(test)]
    wait_started: Option<Arc<tokio::sync::Notify>>,
}

impl Readiness {
    // Only Unix-gated scope-watch and consent tests build a ready connection
    // this way, so a Windows test build would see it as dead code.
    #[cfg(all(any(test, feature = "test-hooks"), unix))]
    pub fn from_started_service_for_test(service: Arc<service::Service>) -> Self {
        let generation = service.generation().into();
        Self {
            shared: Arc::new(Shared::new(State::Ready(service, None))),
            generation,
            #[cfg(test)]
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
        self.handoff_startup();
        self.shared.owner.retire();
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
        #[cfg(any(test, feature = "test-hooks"))] before_open: Option<Box<dyn FnOnce() + Send>>,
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
                let _entered = runtime.enter();
                let mut opened =
                    service::OpenedStartup::open(&storage_dir, shared.owner.clone(), move || {
                        #[cfg(any(test, feature = "test-hooks"))]
                        if let Some(before_open) = before_open {
                            before_open();
                        }
                    });
                let service = service::start_opened(
                    &mut opened,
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
                shared.finish_ends(&opened, service);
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
        self.0.drop_unsettled_ends();
    }
}

#[derive(Clone)]
pub struct Launch {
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

    pub(super) async fn blocked_start(
        storage: &Path,
    ) -> (
        Startup,
        Readiness,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        blocked_start_with_notice(storage, Arc::new(|_| {})).await
    }

    async fn blocked_start_with_notice(
        storage: &Path,
        notify: service::EndNotice,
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
                notify,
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

    pub(super) async fn finish_worker(worker: std::thread::JoinHandle<()>) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !worker.is_finished() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("speech startup worker finished after releasing its database gate");
        worker.join().unwrap();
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
        finish_worker(successor_worker).await;
        let before = launch(
            storage.path().into(),
            "before-stale-startup",
            ready.clone(),
            Duration::from_secs(1),
        );
        assert!(speech_for_ticket(before.value().unwrap()).is_some());

        drop(release_stale);
        finish_worker(stale_worker).await;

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

    pub(super) fn queue_end(
        ready: &Readiness,
        name: &str,
    ) -> tokio::sync::oneshot::Receiver<Result<(), crate::gh_shim_speech::Refusal>> {
        use crate::gh_shim_speech::{
            scope::{validate_scope_identity, Answer},
            ScopeRole,
        };
        use subc_protocol::session::ModuleControlResponseToModule;
        let stamp = ScopeStamp::new(
            subc_protocol::Principal::Reserved {
                module_id: "prefrontal".into(),
            },
            name,
            1,
            ScopeKind::Head,
        );
        let reply = ModuleControlResponseToModule::ScopeDescribe {
            status: subc_protocol::scope::ScopeStatus::Ended,
            scope_epoch: Some(stamp.scope_epoch),
            daemon_incarnation: "fixture-daemon".into(),
            owner_synced: true,
            owner_configured: true,
            scope: None,
        };
        let Answer::Ended(proof) = validate_scope_identity(
            &stamp,
            ScopeRole::Authority,
            &reply,
            ready.generation(),
            ready.generation(),
            0,
        )
        .unwrap() else {
            panic!("expected a definitive scope end");
        };
        let EndAdmission::Queued(outcome) = ready.enqueue_end(stamp, proof) else {
            panic!("startup was still behind the database latch");
        };
        outcome
    }

    #[tokio::test]
    async fn startup_persists_queued_scope_ends_in_order_off_the_frame_runtime() {
        let storage = tempfile::tempdir().unwrap();
        let (notice, mut notices) = mpsc::unbounded_channel();
        let (_startup, ready, release, worker) = blocked_start_with_notice(
            storage.path(),
            Arc::new(move |stamp| {
                let _ = notice.send((stamp.scope_ref, std::thread::current().id()));
            }),
        )
        .await;
        let first = queue_end(&ready, "first-end");
        let second = queue_end(&ready, "second-end");
        assert!(notices.try_recv().is_err());
        let worker_thread = worker.thread().id();
        drop(release);
        tokio::time::timeout(Duration::from_secs(5), async {
            first.await.unwrap().unwrap();
            second.await.unwrap().unwrap();
            assert!(ready.service().await.is_some());
            assert_eq!(
                notices.try_recv().unwrap(),
                ("first-end".into(), worker_thread)
            );
            assert_eq!(
                notices.try_recv().unwrap(),
                ("second-end".into(), worker_thread)
            );
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn retired_startup_persists_handed_off_scope_end_without_publishing() {
        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().join("aft.db");
        drop(crate::db::open(&path).unwrap());
        let (startup, ready, release, worker) = blocked_start(storage.path()).await;
        let persisted = queue_end(&ready, "retired-end");
        startup.handoff_startup();
        assert!(ready.service().await.is_none());
        let finished = startup.wait_for_handoff();
        tokio::pin!(finished);
        tokio::select! {
            biased;
            _ = &mut finished => panic!("handoff completed while the database was still blocked"),
            _ = tokio::task::yield_now() => {},
        }
        drop(release);
        finished.await;
        persisted.await.unwrap().unwrap();
        finish_worker(worker).await;
        assert!(crate::gh_shim_speech::test_bridge::lookup(storage.path()).is_none());
        let conn = crate::db::open(&path).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM gh_speech_scope_ends WHERE scope_ref = 'retired-end'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn retired_startup_drops_unpersisted_ends_after_handoff_deadline() {
        let storage = tempfile::tempdir().unwrap();
        let (startup, ready, release, worker) = blocked_start(storage.path()).await;
        let mut persisted = queue_end(&ready, "too-late-end");
        startup.handoff_startup();
        tokio::time::timeout(Duration::from_secs(5), startup.wait_for_handoff())
            .await
            .expect("handoff cannot wait indefinitely for a blocked database open");
        assert!(matches!(
            persisted.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        drop(release);
        finish_worker(worker).await;
        assert!(
            persisted.await.is_err(),
            "finished after the handoff deadline, so the proof must not have been written"
        );
    }
}
