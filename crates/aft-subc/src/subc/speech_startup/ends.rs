use super::{service, Arc, Instant, Readiness, Shared, Startup, State};
use crate::gh_shim_speech::{scope::ValidatedEnd, Code, Refusal};
use std::{collections::VecDeque, time::Duration};
use subc_protocol::scope::ScopeStamp;
use tokio::sync::oneshot;

const HANDOFF_WINDOW: Duration = Duration::from_secs(1);
const PROOF_WINDOW: Duration = Duration::from_secs(5);
const WRITE_BUSY_WAIT: Duration = Duration::from_millis(50);
const WRITE_RETRY_DELAY: Duration = Duration::from_millis(100);

fn handoff_now() -> Instant {
    #[cfg(test)]
    return tokio::time::Instant::now().into_std();
    #[cfg(not(test))]
    Instant::now()
}

#[cfg(test)]
type Hook<T> = Arc<dyn Fn(T) + Send + Sync>;

#[cfg(test)]
#[derive(Default)]
pub(super) struct TestHooks {
    before_first_write: Option<Box<dyn FnOnce() + Send>>,
    after_write: Option<Hook<(String, bool)>>,
    warning: Option<Hook<String>>,
}

struct End {
    stamp: ScopeStamp,
    proof: ValidatedEnd,
    outcome: oneshot::Sender<Result<(), Refusal>>,
}

#[derive(Default)]
pub(super) struct Queue {
    pending: VecDeque<End>,
    after_ready: Vec<(ScopeStamp, ValidatedEnd)>,
    writing: bool,
    deadline: Option<Instant>,
    reported_timeout: bool,
}

impl Queue {
    fn unsettled(&self) -> usize {
        self.pending.len() + self.after_ready.len() + usize::from(self.writing)
    }

    fn take_timeout_report(&mut self) -> Option<usize> {
        if !self.reported_timeout && self.unsettled() != 0 {
            self.reported_timeout = true;
            return Some(self.unsettled());
        }
        None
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
    fn report_timeout(&self, count: Option<usize>) {
        let Some(count) = count else { return };
        let message = format!("speech startup handoff deadline expired with {count} exact scope end(s) not yet persisted");
        #[cfg(test)]
        {
            let warning = self.end_hooks.lock().warning.clone();
            if let Some(warning) = warning {
                warning(message);
                return;
            }
        }
        log::warn!("{message}");
    }

    #[cfg(test)]
    fn before_first_end_write(&self) {
        let before = self.end_hooks.lock().before_first_write.take();
        if let Some(before) = before {
            before();
        }
    }

    #[cfg(test)]
    fn observe_end_write(&self, stamp: &ScopeStamp, persisted: bool) {
        let after = self.end_hooks.lock().after_write.clone();
        if let Some(after) = after {
            after((stamp.scope_ref.clone(), persisted));
        }
    }

    pub(super) fn drop_unsettled_ends(&self) {
        let mut ends = self.ends.lock();
        let count = ends.unsettled();
        let pending = std::mem::take(&mut ends.pending);
        let after_ready = std::mem::take(&mut ends.after_ready);
        ends.writing = false;
        let reported_timeout = ends.reported_timeout;
        drop(ends);
        if count != 0 && !reported_timeout {
            log::warn!("speech startup stopped with {count} unpersisted exact scope end(s)");
        }
        drop((pending, after_ready));
        self.updated.notify_waiters();
    }

    pub(super) fn finish_ends(
        &self,
        opened: &service::OpenedStartup,
        service: Option<Arc<service::Service>>,
    ) {
        let mut ready = service
            .as_ref()
            .map(|service| State::Ready(service.clone(), Some(service.runtime_guard())));
        loop {
            let end = {
                // Admitting one more proof and publishing Ready must be
                // mutually exclusive. Neither lock covers a SQLite call.
                let mut state = self.state.lock();
                let mut ends = self.ends.lock();
                if ends
                    .deadline
                    .is_some_and(|deadline| deadline <= handoff_now())
                {
                    drop(ends);
                    drop(state);
                    self.expire_queued_ends();
                    return;
                }
                let Some(end) = ends.pending.pop_front() else {
                    if matches!(*state, State::Starting) {
                        *state = ready.take().unwrap_or(State::Unavailable);
                    }
                    // Only a published Ready connection can hand off retries
                    // to the service, which may keep its lease while retrying.
                    let after_ready = if matches!(*state, State::Ready(..)) {
                        std::mem::take(&mut ends.after_ready)
                    } else {
                        Vec::new()
                    };
                    let cutoff = ends.deadline.filter(|_| !ends.after_ready.is_empty());
                    drop(ends);
                    drop(state);
                    self.notify();
                    if let Some(service) = &service {
                        for (stamp, proof) in after_ready {
                            let _ = service.record_end(&stamp, proof);
                        }
                    }
                    if let Some(cutoff) = cutoff {
                        // Drain won before Ready. Count the retained proofs in
                        // the cutoff warning, but don't start service retries.
                        std::thread::sleep(cutoff.saturating_duration_since(handoff_now()));
                        self.expire_queued_ends();
                    }
                    return;
                };
                ends.writing = true;
                end
            };
            #[cfg(test)]
            self.before_first_end_write();
            let Some(result) = self.persist_queued_end(opened, service.as_deref(), &end) else {
                self.expire_queued_ends();
                return;
            };
            {
                let mut ends = self.ends.lock();
                if result.is_err() {
                    ends.after_ready.push((end.stamp, end.proof));
                }
                ends.writing = false;
            }
            // The scope monitor can kill the ended scope's shells immediately
            // without waiting for the durable write to be retried after Ready.
            let _ = end.outcome.send(result);
            self.updated.notify_waiters();
        }
    }

    fn persist_queued_end(
        &self,
        opened: &service::OpenedStartup,
        service: Option<&service::Service>,
        end: &End,
    ) -> Option<Result<(), Refusal>> {
        // A busy writer may recover, but its retries must finish before the
        // next proof starts. The Ready service's retry thread has no such bound.
        let proof_deadline = handoff_now() + PROOF_WINDOW;
        let mut last_busy = None;
        loop {
            let handoff = self.handoff_budget(WRITE_BUSY_WAIT);
            if handoff.is_zero() {
                return None;
            }
            let budget = handoff.min(proof_deadline.saturating_duration_since(handoff_now()));
            if budget.is_zero() {
                return Some(Err(last_busy.unwrap_or_else(|| {
                    Refusal::new(Code::AuthorityUnavailable, "storage_busy")
                })));
            }
            let result = opened.persist_end(&end.stamp, &end.proof, budget, service);
            #[cfg(test)]
            self.observe_end_write(&end.stamp, result.is_ok());
            let error = match result {
                Ok(()) => return Some(Ok(())),
                Err(error) => error,
            };
            if last_busy.is_none() {
                log::warn!("speech scope-end persistence failed scope_ref={:?} scope_epoch={} code={:?} reason={}", end.stamp.scope_ref, end.stamp.scope_epoch, error.code, error.reason);
            }
            // An unopened store also reports storage_busy, but has no
            // connection to retry. With an open store this reason comes from
            // SQLite BUSY or LOCKED errors; other failures settle immediately.
            if !opened.store_opened()
                || error.code != Code::AuthorityUnavailable
                || error.reason != "storage_busy"
            {
                return Some(Err(error));
            }
            last_busy = Some(error);
            let delay = self
                .handoff_budget(WRITE_RETRY_DELAY)
                .min(proof_deadline.saturating_duration_since(handoff_now()));
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
        }
    }

    fn handoff_budget(&self, cap: Duration) -> Duration {
        self.ends.lock().deadline.map_or(cap, |deadline| {
            cap.min(deadline.saturating_duration_since(handoff_now()))
        })
    }

    fn expire_queued_ends(&self) {
        let mut ends = self.ends.lock();
        let report = ends.take_timeout_report();
        let expired = std::mem::take(&mut ends.pending);
        let after_ready = std::mem::take(&mut ends.after_ready);
        ends.writing = false;
        drop(ends);
        self.report_timeout(report);
        drop((expired, after_ready));
        self.notify();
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
            ends.deadline = Some(handoff_now() + HANDOFF_WINDOW);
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
            self.shared.report_timeout(report);
        }
    }
}

#[cfg(test)]
mod tests;
