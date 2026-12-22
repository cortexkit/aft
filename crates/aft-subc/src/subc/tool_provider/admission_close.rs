use std::collections::HashMap;
use std::sync::{atomic::Ordering, Arc};

use super::{call_log::Receipt, LedgerEdge, LedgerWait};
use crate::db::{call_ledger as ledger, DbMutex};
use crate::subc::{AdmissionWait, DispatchPathMetrics, RouteChannel, SubcError, WriterSender};

pub(super) struct Undispatched {
    pub(super) db: Arc<DbMutex>,
    pub(super) key: ledger::Key,
    pub(super) event_id: String,
}

/// An admission that a drain ended while its call was still being recorded.
pub(super) struct Drained(AdmissionWait);

/// Take over the answer of a call that a drain ended while it was being
/// recorded. A cancelled call is not taken: the frame loop ends it as cancelled.
pub(super) fn take_drained(
    waiting: &mut HashMap<(RouteChannel, u64), LedgerWait>,
    request: &subc_protocol::Frame,
) -> Option<Drained> {
    let route = crate::subc::route_key(request.header.channel, request.header.epoch);
    let key = (route, request.header.corr);
    waiting
        .get(&key)
        .filter(|wait| wait.drained && !wait.cancel.is_cancelled())?;
    let wait = waiting.remove(&key)?;
    wait.terminal_claim.store(true, Ordering::SeqCst);
    Some(Drained(wait.admission))
}

impl Drained {
    /// Ask the caller to retry. The call never started, so its row is removed
    /// first: a retry that arrives at once must find its key free.
    pub(super) async fn answer(
        self,
        row: Option<Undispatched>,
        writer: WriterSender,
        metrics: Arc<DispatchPathMetrics>,
    ) {
        let _response = crate::subc::ResponseTaskGuard::new(&metrics);
        if let Some(row) = row {
            row.forget().await;
        }
        if let Ok(frame) = self.0.draining_frame() {
            let _ = crate::subc::send_reliable_writer_frame(
                &writer,
                &metrics,
                frame,
                "drained ledger admission",
            )
            .await;
        }
    }
}

impl Undispatched {
    async fn forget(self) {
        let forgotten = tokio::task::spawn_blocking(move || {
            let conn = self.db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
            ledger::forget_undispatched(&conn, &self.key, &self.event_id)
        })
        .await;
        match forgotten {
            // False only when a withdrawal or another settlement came first.
            Ok(Ok(_)) => {}
            Ok(Err(error)) => log::warn!("drained call's ledger row was not removed: {error}"),
            Err(error) => log::warn!("drained call's ledger row was not removed: {error}"),
        }
    }

    pub(super) fn settle(self, receipt: Option<Receipt>) {
        tokio::task::spawn_blocking(move || {
            let result = (|| -> rusqlite::Result<bool> {
                let conn = self.db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
                if !ledger::get(&conn, &self.key)?.is_some_and(|row| row.event_id == self.event_id)
                {
                    return Ok(false);
                }
                ledger::settle(
                    &conn,
                    &self.key,
                    &ledger::not_started(&self.key, "cancelled"),
                    "not_started",
                    Some("cancelled"),
                    ledger::now_ms(),
                )
            })();
            match result {
                Ok(true) => {
                    if let Some(receipt) = receipt {
                        receipt.answer("late", None).log();
                    }
                }
                Ok(false) => {}
                Err(error) => log::warn!("call ledger pre-dispatch settlement failed: {error}"),
            }
        });
    }
}

impl LedgerEdge {
    // Called with the waiting registry locked, excluding publication by the
    // admission task. A repeat never installs a call or owns the ledger row.
    pub(super) fn retire_wait(&self, key: (RouteChannel, u64), wait: &mut LedgerWait) -> bool {
        if wait.terminal_claim.swap(true, Ordering::SeqCst) {
            return false;
        }
        wait.cancel.cancel();
        if let Some(new) = wait.undispatched.take() {
            self.calls.lock().unwrap().remove(&key);
            new.settle(self.call_log.take_disconnected(key.0, key.1));
        }
        true
    }

    /// End every admission wait because AFT is restarting. None of these calls
    /// started, so each is told to retry, except a call that was already
    /// cancelled. A new call's answer follows the removal of its ledger row;
    /// the returned frames can be sent at once.
    pub(in crate::subc) fn drain_for_module_drain(
        &self,
        writer: &WriterSender,
        metrics: &Arc<DispatchPathMetrics>,
    ) -> Result<Vec<subc_protocol::Frame>, SubcError> {
        let mut frames = Vec::new();
        self.waiting.lock().unwrap().retain(|&key, wait| {
            let recording = wait.undispatched.is_none() && !wait.attached_repeat;
            if recording && !wait.terminal_claim.load(Ordering::SeqCst) {
                wait.drained = true;
                return true;
            }
            let row = if wait.cancel.is_cancelled() {
                None
            } else {
                wait.undispatched.take()
            };
            let cancelled = wait.undispatched.is_some();
            if !self.retire_wait(key, wait) {
                return false;
            }
            if let Some(row) = row {
                self.calls.lock().unwrap().remove(&key);
                let drained = Drained(wait.admission.clone());
                tokio::spawn(drained.answer(Some(row), writer.clone(), metrics.clone()));
            } else if cancelled {
                frames.push(crate::subc::queued_call::cancelled_frame(
                    key.0,
                    key.1,
                    wait.admission.meta,
                ));
            } else {
                frames.push(wait.admission.draining_frame());
            }
            false
        });
        frames.into_iter().collect()
    }

    /// End the ledger's wait for a recorded call that the frame loop is about
    /// to dispatch or refuse. False when the call must get neither: it already
    /// has its answer, or a withdrawal or cancellation arrived meanwhile and
    /// its answer is sent here.
    pub(in crate::subc) async fn take_admitted(
        &self,
        request: &subc_protocol::Frame,
        route_open: bool,
        writer: &WriterSender,
        metrics: &Arc<DispatchPathMetrics>,
    ) -> Result<bool, SubcError> {
        if !self.has_waiting(request) {
            return Ok(false);
        }
        let route = crate::subc::route_key(request.header.channel, request.header.epoch);
        if self.is_withdrawn(request) {
            // tool.withdraw settled this call before the person was asked to
            // approve it: end it without asking.
            self.finish_waiting(request);
            let withdrawn = self
                .withdrawn_frame(
                    route,
                    request.header.corr,
                    request.header.ver,
                    request.header.flags,
                )
                .transpose()
                .map_err(SubcError::FrameBuild)?;
            if let Some(frame) = withdrawn.filter(|_| route_open) {
                crate::subc::send_reliable_writer_frame(
                    writer,
                    metrics,
                    frame,
                    "withdrawn held call",
                )
                .await?;
            }
            return Ok(false);
        }
        if self.finish_waiting(request) {
            crate::subc::wire::spawn_reliable_writer_frame(
                writer,
                metrics,
                Self::cancelled_frame(request)?,
                "cancelled ledger admission",
            );
            return Ok(false);
        }
        Ok(true)
    }

    pub(in crate::subc) async fn close_route(
        &self,
        route: RouteChannel,
        writer: &WriterSender,
        metrics: &DispatchPathMetrics,
    ) -> Result<(), SubcError> {
        let frames = self.release_route_admissions(route)?;
        for frame in frames {
            crate::subc::send_reliable_writer_frame(writer, metrics, frame, "released queued call")
                .await?;
        }
        Ok(())
    }

    pub(in crate::subc) fn release_route_admissions(
        &self,
        route: RouteChannel,
    ) -> Result<Vec<subc_protocol::Frame>, SubcError> {
        self.received
            .lock()
            .unwrap()
            .retain(|(key, _), _| *key != route);
        let mut waiting = self.waiting.lock().unwrap();
        let mut frames = Vec::new();
        waiting.retain(|key, wait| {
            // A new custodied admission can finish with the authenticated
            // identity it captured. A repeat is only waiting for an existing call.
            if key.0 != route || (wait.custody_identity.is_some() && !wait.attached_repeat) {
                return true;
            }
            if self.retire_wait(*key, wait) {
                frames.push(
                    wait.admission
                        .released_frame_for_close(wait.attached_repeat),
                );
            }
            false
        });
        frames.into_iter().collect()
    }
}
