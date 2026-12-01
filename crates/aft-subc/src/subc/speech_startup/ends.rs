use super::{service, Arc, Instant, Readiness, Shared, Startup, State};
use crate::gh_shim_speech::{scope::ValidatedEnd, Refusal};
use std::{collections::VecDeque, time::Duration};
use subc_protocol::scope::ScopeStamp;
use tokio::sync::oneshot;

const HANDOFF_WINDOW: Duration = Duration::from_secs(1);

struct End {
    stamp: ScopeStamp,
    proof: ValidatedEnd,
    outcome: oneshot::Sender<Result<(), Refusal>>,
}

#[derive(Default)]
pub(super) struct Queue {
    pending: VecDeque<End>,
    writing: bool,
    deadline: Option<Instant>,
    reported_timeout: bool,
}

impl Queue {
    fn unsettled(&self) -> usize {
        self.pending.len() + usize::from(self.writing)
    }

    fn take_timeout_report(&mut self) -> Option<usize> {
        if !self.reported_timeout && self.unsettled() != 0 {
            self.reported_timeout = true;
            return Some(self.unsettled());
        }
        None
    }
}

fn report_timeout(count: Option<usize>) {
    if let Some(count) = count {
        log::warn!("speech startup handoff deadline expired with {count} exact scope end(s) not yet persisted");
    }
}

pub(in super::super) enum EndAdmission {
    Queued(oneshot::Receiver<Result<(), Refusal>>),
    Ready(Arc<service::Service>, ValidatedEnd),
    Unavailable,
}

impl Readiness {
    pub(in super::super) fn enqueue_end(
        &self,
        stamp: ScopeStamp,
        proof: ValidatedEnd,
    ) -> EndAdmission {
        let state = self.shared.state.lock();
        match &*state {
            State::Starting => {
                let (outcome, receiver) = oneshot::channel();
                self.shared.ends.lock().pending.push_back(End {
                    stamp,
                    proof,
                    outcome,
                });
                EndAdmission::Queued(receiver)
            }
            State::Ready(service, _) => EndAdmission::Ready(service.clone(), proof),
            State::Unavailable => EndAdmission::Unavailable,
        }
    }
}

impl Shared {
    pub(super) fn drop_unsettled_ends(&self) {
        let mut ends = self.ends.lock();
        let count = ends.unsettled();
        let pending = std::mem::take(&mut ends.pending);
        ends.writing = false;
        let reported_timeout = ends.reported_timeout;
        drop(ends);
        if count != 0 && !reported_timeout {
            log::warn!("speech startup stopped with {count} unpersisted exact scope end(s)");
        }
        drop(pending);
        self.updated.notify_waiters();
    }

    pub(super) fn finish_ends(
        &self,
        opened: &mut service::OpenedStartup,
        service: Option<Arc<service::Service>>,
        store_opened: bool,
    ) {
        let mut ready = service
            .as_ref()
            .map(|service| State::Ready(service.clone(), Some(service.runtime_guard())));
        loop {
            let (end, budget) = {
                // Admitting one more proof and publishing Ready must be
                // mutually exclusive. Neither lock covers a SQLite call.
                let mut state = self.state.lock();
                let mut ends = self.ends.lock();
                let budget = ends
                    .deadline
                    .map(|deadline| deadline.saturating_duration_since(Instant::now()));
                if budget.is_some_and(|budget| budget.is_zero()) {
                    let report = ends.take_timeout_report();
                    let expired = std::mem::take(&mut ends.pending);
                    drop(ends);
                    drop(state);
                    report_timeout(report);
                    drop(expired);
                    self.notify();
                    return;
                }
                let Some(end) = ends.pending.pop_front() else {
                    if matches!(*state, State::Starting) {
                        *state = ready.take().unwrap_or(State::Unavailable);
                    }
                    drop(ends);
                    drop(state);
                    self.notify();
                    return;
                };
                ends.writing = true;
                (end, budget)
            };
            let result = if let (Some(service), true) = (&service, store_opened) {
                service.record_end(&end.stamp, end.proof)
            } else {
                opened.persist_end(&end.proof, budget.unwrap_or(HANDOFF_WINDOW))
            };
            if let Err(error) = &result {
                log::warn!("speech scope-end persistence failed scope_ref={:?} scope_epoch={} code={:?} reason={}", end.stamp.scope_ref, end.stamp.scope_epoch, error.code, error.reason);
            }
            let _ = end.outcome.send(result);
            self.ends.lock().writing = false;
            self.updated.notify_waiters();
        }
    }
}

impl Startup {
    pub(in super::super) async fn stop_monitor(
        &mut self,
        monitor: &mut tokio::task::JoinHandle<()>,
    ) {
        self.handoff_startup();
        monitor.abort();
        // An aborted monitor may still be publishing scope-end revocations.
        if tokio::time::timeout(Duration::from_millis(100), monitor)
            .await
            .is_err()
        {
            self.retain_until_process_exit();
        }
        self.wait_for_handoff().await;
    }

    pub(in super::super) fn handoff_startup(&self) {
        let mut state = self.shared.state.lock();
        if !matches!(*state, State::Starting) {
            return;
        }
        self.shared.owner.retire();
        *state = State::Unavailable;
        let mut ends = self.shared.ends.lock();
        if ends.unsettled() != 0 {
            ends.deadline = Some(Instant::now() + HANDOFF_WINDOW);
        }
        drop(ends);
        drop(state);
        self.shared.notify();
    }

    pub(in super::super) async fn wait_for_handoff(&self) {
        let deadline = self.shared.ends.lock().deadline;
        let Some(deadline) = deadline else { return };
        if tokio::time::timeout_at(deadline.into(), async {
            loop {
                let update = self.shared.updated.notified();
                tokio::pin!(update);
                update.as_mut().enable();
                if self.shared.ends.lock().unsettled() == 0 {
                    return;
                }
                update.await;
            }
        })
        .await
        .is_err()
        {
            let report = self.shared.ends.lock().take_timeout_report();
            report_timeout(report);
        }
    }
}
