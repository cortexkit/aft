use std::{path::Path, sync::Arc, time::Instant};

use tokio::{runtime::Handle, sync::watch};

use super::readiness;
use crate::{gh_shim_relay::GhRelay, gh_shim_speech::service};

enum State {
    Starting,
    Ready(Arc<service::Service>, Option<service::RuntimeGuard>),
    Unavailable,
}

#[derive(Clone)]
pub(super) struct Readiness {
    state: watch::Receiver<State>,
    runtime: Handle,
    generation: Arc<str>,
    #[cfg(test)]
    wait_started: Option<Arc<tokio::sync::Notify>>,
}

impl Readiness {
    #[cfg(test)]
    pub(super) fn from_started_service_for_test(service: Arc<service::Service>) -> Self {
        let generation = service.generation().into();
        let (_, state) = watch::channel(State::Ready(service, None));
        Self {
            state,
            runtime: Handle::current(),
            generation,
            wait_started: None,
        }
    }

    pub(super) fn generation(&self) -> &str {
        &self.generation
    }

    pub(super) fn snapshot(&self) -> (Option<Arc<service::Service>>, bool) {
        match &*self.state.borrow() {
            State::Starting => (None, true),
            State::Ready(service, _) => (Some(service.clone()), false),
            State::Unavailable => (None, false),
        }
    }

    pub(super) async fn service(&self) -> Option<Arc<service::Service>> {
        let mut state = self.state.clone();
        let settled = state
            .wait_for(|state| !matches!(state, State::Starting))
            .await
            .ok()?;
        match &*settled {
            State::Ready(service, _) => Some(service.clone()),
            _ => None,
        }
    }

    fn ready_for_launch(&self, launch_deadline: Instant) -> bool {
        let (ready, starting) = self.snapshot();
        if !starting {
            return ready.is_some();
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
        // The executor's launch thread may wait; the daemon frame loop may not.
        self.runtime.block_on(async {
            tokio::time::timeout_at(deadline.into(), self.service())
                .await
                .is_ok_and(|ready| ready.is_some() && Instant::now() < deadline)
        })
    }
}

pub(super) struct Startup {
    state: watch::Sender<State>,
    retain: bool,
}

impl Startup {
    pub(super) fn retain_until_process_exit(&mut self) {
        self.retain = true;
    }

    pub(super) fn retire(&self) {
        if let State::Ready(_, Some(guard)) = self.state.send_replace(State::Unavailable) {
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
    let (state, receiver) = watch::channel(State::Starting);
    let ready = Readiness {
        state: receiver,
        runtime: Handle::current(),
        generation: format!("{:p}", Arc::as_ptr(control)).into(),
        #[cfg(test)]
        wait_started: None,
    };
    (
        Startup {
            state,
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
    ) {
        let state = self.state.clone();
        let storage_dir = storage_dir.to_path_buf();
        let relay = relay.clone();
        let generation = format!("{:p}", Arc::as_ptr(control));
        let describe_supported = control.advertises(subc_protocol::scope::SCOPE_DESCRIBE_OP);
        let speech_control = Arc::downgrade(control);
        let runtime = Handle::current();
        if let Err(error) = std::thread::Builder::new()
            .name("aft-speech-startup".into())
            .spawn(move || {
                let _completion = CompleteOnExit(&state);
                #[cfg(test)]
                if let Some(before_open) = before_open {
                    before_open();
                }
                if !matches!(&*state.borrow(), State::Starting) {
                    return;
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
                // Drop an unclaimed guard on the worker, not while holding the publication lock.
                let mut ready = Some(State::Ready(service, Some(guard)));
                state.send_if_modified(|current| {
                    if matches!(current, State::Starting) {
                        *current = ready.take().unwrap();
                        true
                    } else {
                        false
                    }
                });
            })
        {
            log::warn!("speech authority initialization unavailable: {error}");
            self.state.send_replace(State::Unavailable);
        }
    }
}

struct CompleteOnExit<'a>(&'a watch::Sender<State>);

impl Drop for CompleteOnExit<'_> {
    fn drop(&mut self) {
        self.0.send_if_modified(|state| {
            if matches!(state, State::Starting) {
                *state = State::Unavailable;
                true
            } else {
                false
            }
        });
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
    use tokio::sync::{mpsc, Notify};

    async fn blocked_start(storage: &Path) -> (Startup, Readiness, std::sync::mpsc::Sender<()>) {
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
        startup.start(
            storage,
            &relay,
            &control,
            Arc::new(|_| {}),
            Some(Box::new(move || {
                at_open.send(()).unwrap();
                let _ = stay_blocked.recv();
            })),
        );
        tokio::time::timeout(Duration::from_secs(5), opening)
            .await
            .unwrap()
            .unwrap();
        (startup, ready, release)
    }

    fn launch(
        storage: PathBuf,
        session: &'static str,
        readiness: Readiness,
        launch_window: Duration,
    ) -> tokio::task::JoinHandle<PendingTicket> {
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
        tokio::task::spawn_blocking(move || {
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
        })
    }

    #[tokio::test]
    async fn launch_waiting_during_startup_captures_speech_once_ready() {
        let storage = tempfile::tempdir().unwrap();
        let (_startup, mut ready, release) = blocked_start(storage.path()).await;
        let waiting = Arc::new(Notify::new());
        ready.wait_started = Some(waiting.clone());
        let launch = launch(
            storage.path().into(),
            "speech-launch-waits",
            ready,
            Duration::from_secs(20),
        );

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
        let (_startup, ready, release) = blocked_start(storage.path()).await;
        let launch = launch(
            storage.path().into(),
            "speech-launch-expires",
            ready.clone(),
            Duration::from_millis(200),
        );

        let ticket = tokio::time::timeout(Duration::from_secs(5), launch)
            .await
            .unwrap()
            .unwrap();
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
}
