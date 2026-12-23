use std::collections::HashMap;
use std::sync::{atomic::Ordering, Arc};
use std::time::{Duration, Instant};

use serde_json::json;

use super::{call_log::Receipt, LedgerEdge, LedgerWait};
use crate::db::{call_ledger as ledger, DbMutex};
use crate::protocol::Response;
use crate::subc::{
    AdmissionWait, DispatchPathMetrics, RouteChannel, RouteIdentity, SubcError, WriterSender,
};

pub(super) struct Undispatched {
    pub(super) db: Arc<DbMutex>,
    pub(super) key: ledger::Key,
    pub(super) event_id: String,
}

/// An admission that a drain ended while its call was still being recorded.
pub(super) struct Drained {
    admission: AdmissionWait,
    custody_identity: Option<RouteIdentity>,
}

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
    Some(Drained {
        admission: wait.admission,
        custody_identity: wait.custody_identity,
    })
}

impl Drained {
    /// Ask the caller to retry. The call never started, so its row is removed
    /// first: a retry that arrives at once must find its key free. If the row
    /// stays, the caller gets the answer a retry would get. A caller
    /// whose route closed can't get this answer. It reads late results instead,
    /// so its row is settled as not started.
    pub(super) async fn answer(
        self,
        row: Option<Undispatched>,
        writer: WriterSender,
        metrics: Arc<DispatchPathMetrics>,
    ) {
        let _response = crate::subc::ResponseTaskGuard::new(&metrics);
        let route_closed = self
            .custody_identity
            .as_ref()
            .is_some_and(RouteIdentity::custody_route_closed);
        if route_closed {
            if let Some(row) = row {
                row.settle(None);
            }
            return;
        }
        let kept = match row {
            Some(row) => row.release().await,
            None => None,
        };
        let frame = match kept {
            Some(answer) => self.admission.recorded_frame(answer),
            None => self.admission.draining_frame(),
        };
        if let Ok(frame) = frame {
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
    /// Free the call's key, or return the answer that stands in its way. If
    /// the row can't be removed, the call is still known not to have started,
    /// so it is answered and settled as such instead of offering a retry.
    async fn release(self) -> Option<ledger::RecordedFrame> {
        let row = Arc::new(self);
        let released = {
            let row = row.clone();
            tokio::task::spawn_blocking(move || {
                retry_busy(RELEASE_BOUND, || row.release_blocking())
            })
            .await
        };
        let error = match released {
            Ok(Ok(answer)) => return answer,
            Ok(Err(error)) => error.to_string(),
            Err(error) => error.to_string(),
        };
        log::warn!("drained call's ledger row was not removed: {error}");
        let answer = ledger::not_started(&row.key, "cancelled");
        tokio::task::spawn_blocking(move || row.settle_logged(None));
        Some(answer)
    }

    fn release_blocking(&self) -> rusqlite::Result<Option<ledger::RecordedFrame>> {
        {
            let conn = self.db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
            if ledger::forget_undispatched(&conn, &self.key, &self.event_id)? {
                return Ok(None);
            }
            // A withdrawal or another settlement came first and kept the row.
            match ledger::get(&conn, &self.key)?.filter(|row| row.event_id == self.event_id) {
                None => return Ok(None),
                Some(row) if row.state == ledger::State::Settled => {
                    return Ok(Some(
                        row.frame
                            .unwrap_or_else(|| ledger::not_retained(&self.key, "unknown")),
                    ));
                }
                Some(_) => {}
            }
        }
        self.settle_blocking()?;
        Ok(Some(ledger::not_started(&self.key, "cancelled")))
    }

    /// Settles the row on the calling thread, which must not be the frame
    /// loop's. False when the row already belongs to a later call.
    pub(super) fn settle_blocking(&self) -> rusqlite::Result<bool> {
        let conn = self.db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
        if !ledger::get(&conn, &self.key)?.is_some_and(|row| row.event_id == self.event_id) {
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
    }

    pub(super) fn settle(self, receipt: Option<Receipt>) {
        tokio::task::spawn_blocking(move || self.settle_logged(receipt));
    }

    fn settle_logged(&self, receipt: Option<Receipt>) {
        match retry_busy(SETTLE_BOUND, || self.settle_blocking()) {
            Ok(true) => {
                if let Some(receipt) = receipt {
                    receipt.answer("late", None).log();
                }
            }
            Ok(false) => {}
            Err(error) => log::warn!("call ledger pre-dispatch settlement failed: {error}"),
        }
    }
}

/// Free the key of a shell call that a drain refused before the person approved
/// it, instead of recording the refusal: a retry would only get it again. `None`
/// when the row must be settled as usual, because the call started or was
/// withdrawn. An error replaces the reply, so no retry is offered then.
pub(super) fn free_unapproved(conn: &rusqlite::Connection, row: &ledger::Row) -> Option<Response> {
    if row.state != ledger::State::Prepared {
        return None;
    }
    let id = "ledger-settle";
    match ledger::forget_undispatched(conn, &row.key, &row.event_id) {
        Ok(true) => Some(Response::success(
            id,
            json!({"outcome": crate::subc::drain::MODULE_DRAINING_ERROR_CODE}),
        )),
        Ok(false) => None,
        Err(error) => Some(Response::error(
            id,
            "database_unavailable",
            error.to_string(),
        )),
    }
}

/// How long a drained call's caller waits for its key to be freed. The drain
/// itself allows about 30 seconds.
pub(super) const RELEASE_BOUND: Duration = Duration::from_secs(8);
/// Nobody waits for this write, so it may outlast a longer lock.
pub(in crate::subc) const SETTLE_BOUND: Duration = Duration::from_secs(30);

/// Run a ledger write again while another process holds the write lock. Each
/// try already waits for SQLite's own busy timeout. Between tries the caller's
/// closure must release the shared connection.
pub(in crate::subc) fn retry_busy<T>(
    bound: Duration,
    mut run: impl FnMut() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let until = Instant::now() + bound;
    loop {
        match run() {
            Err(error) if crate::db::is_busy_error(&error) && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(50));
            }
            result => return result,
        }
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

    /// The connection is gone, so no request is answered. Admitted calls that
    /// were never dispatched are settled `not_started`, so they are not later
    /// reported as having run with an unknown outcome.
    pub(in crate::subc) fn close(&self) {
        self.call_log.disconnect();
        self.received.lock().unwrap().clear();
        for (key, mut wait) in self.waiting.lock().unwrap().drain() {
            self.retire_wait(key, &mut wait);
        }
    }

    /// Stop tracking a call that already got its held reply and whose result
    /// goes straight to its ledger row, so no terminal frame would remove it.
    pub(in crate::subc) fn forget_call(&self, route: RouteChannel, corr: u64) {
        self.calls.lock().unwrap().remove(&(route, corr));
    }

    pub(in crate::subc) fn has_waiting(&self, request: &subc_protocol::Frame) -> bool {
        self.waiting.lock().unwrap().contains_key(&(
            crate::subc::route_key(request.header.channel, request.header.epoch),
            request.header.corr,
        ))
    }

    pub(in crate::subc) fn held_since(&self) -> Vec<Instant> {
        self.waiting
            .lock()
            .unwrap()
            .values()
            .map(|wait| wait.admission.held_since)
            .collect()
    }

    pub(in crate::subc) fn finish_waiting(&self, request: &subc_protocol::Frame) -> bool {
        let key = (
            crate::subc::route_key(request.header.channel, request.header.epoch),
            request.header.corr,
        );
        self.received.lock().unwrap().remove(&key);
        self.waiting
            .lock()
            .unwrap()
            .remove(&key)
            .is_some_and(|mut wait| {
                let cancelled = wait.cancel.is_cancelled();
                if cancelled {
                    self.retire_wait(key, &mut wait);
                }
                cancelled
            })
    }

    /// Only a new call the ledger is handing back can use its saved identity
    /// after route removal. Traffic from the retired route cannot use it.
    pub(in crate::subc) fn custody_handoff(
        &self,
        route: RouteChannel,
        corr: u64,
    ) -> Option<RouteIdentity> {
        self.waiting
            .lock()
            .unwrap()
            .get(&(route, corr))
            .filter(|wait| wait.undispatched.is_some())?
            .custody_identity
            .clone()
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
                let drained = Drained {
                    admission: wait.admission.clone(),
                    custody_identity: wait.custody_identity.clone(),
                };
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
            // Delivery runs in its own task: a full writer must not park the
            // frame loop for a call that already ended.
            return Self::cancelled_frame(request).map(|cancelled| {
                crate::subc::wire::spawn_reliable_writer_frame(
                    writer,
                    metrics,
                    cancelled,
                    "cancelled ledger admission",
                );
                false
            });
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
