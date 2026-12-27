use super::admission_close::{retry_busy, RELEASE_BOUND};
use super::{attach, LedgerEdge};
use crate::context::{AppContext, Executor};
use crate::db::call_ledger::{self as ledger_db, Admission, Row, State};
use crate::executor::Lane;
use crate::protocol::Response;
use crate::subc::wire::WriterFrame;
use crate::subc::{
    await_executor_response, occipital_carrier_route, route_key, send_reliable_writer_frame,
    step_order, DispatchPathMetrics, PersistentCancelSignal, ResponseTaskGuard, RouteChannel,
    SubcError, WriterSender,
};
use std::sync::Arc;

pub(in crate::subc) enum LedgerStopOutcome {
    Stopped,
    Settled,
}

pub(in crate::subc) struct LedgerStop {
    pub request: (RouteChannel, u64),
    pub confirmation: Option<tokio::sync::oneshot::Receiver<LedgerStopOutcome>>,
}

/// What the ledger says about a stopped step call.
enum Ended {
    /// Its key now has a saved cancelled result, which a resend gets too.
    NotStarted,
    /// It repeated a call that finished.
    Finished(Box<Row>),
    /// No row describes it: its key names another call or one still running,
    /// the call it repeated is gone, or the ledger could not be used.
    NotRecorded,
}

/// Records a call that was stopped before its admission as cancelled and not
/// started, unless its key already names a call. Its caller waits for this.
fn record_cancelled(
    ctx: &AppContext,
    request_id: &str,
    call: &step_order::LedgerCall,
    include_body: bool,
) -> Result<Admission, String> {
    if let Some(refusal) = ctx.database_runtime_refusal(request_id, "bash") {
        return Err(refusal.data["message"].as_str().unwrap_or_default().into());
    }
    let db = ctx.db().ok_or("the call ledger is unavailable")?;
    retry_busy(RELEASE_BOUND, || {
        let conn = db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
        let now = ledger_db::now_ms();
        let write = ledger_db::admit_not_started_committed(
            &conn,
            &call.key,
            &call.digest,
            call.scope.as_ref(),
            "cancelled",
            include_body,
            now,
        )?;
        drop(conn);
        Ok(write.finish())
    })
    .map_err(|error| error.to_string())
}

impl LedgerEdge {
    /// Answers a keyed call that a session stop removed while it waited for its
    /// step's order. The call has no ledger row, so without one a resend of its
    /// key would run after the stop. The row is written on the ledger lane,
    /// where a later resend queues behind it, and before the reply goes out.
    pub(in crate::subc) fn stop_step_call(
        self: &Arc<Self>,
        call: step_order::StoppedCall,
        executor: &Executor,
        writer: &WriterSender,
        metrics: &Arc<DispatchPathMetrics>,
    ) -> LedgerStop {
        let step_order::StoppedCall {
            frame,
            owner,
            ledger,
            check,
        } = call;
        let ledger = ledger.expect("a keyed step call");
        let header = &frame.frame.header;
        let request = (route_key(header.channel, header.epoch), header.corr);
        // A checked call is known not to have run. An unchecked key may name
        // an earlier call that finished; then this stop ended nothing.
        let (report, confirmation) = tokio::sync::oneshot::channel();
        let confirmation = check.is_some().then_some(confirmation);

        let carrier = occipital_carrier_route(&owner);
        let include_body = owner.tool_result_body && !carrier;
        let key = ledger.key.clone();
        let id = format!("ledger-stop-{}-{}", request.0.channel, request.1);
        let job_id = id.clone();
        let (result_tx, result) = tokio::sync::oneshot::channel();
        let job = executor.submit_async(
            owner.root.clone(),
            Lane::CallLedger,
            id.clone(),
            Box::new(move |ctx| {
                // The lookup of the key ran before this job. The call it found
                // may have been acknowledged since, which deletes its row and
                // frees the key for a later call. This request may only get
                // the result of the call it found, never of the later one.
                let ended = match check.and_then(|check| check.take()) {
                    Some((Ok(Some(Admission::Repeat(row))), _)) if row.state == State::Settled => {
                        Ended::Finished(Box::new(row))
                    }
                    Some((Ok(Some(Admission::Repeat(row))), _)) => {
                        match attach::read(ctx, &ledger.key, &row.event_id, include_body) {
                            attach::AttachRead::Settled(row) => Ended::Finished(row),
                            _ => Ended::NotRecorded,
                        }
                    }
                    Some((Ok(Some(_)), _)) => Ended::NotRecorded,
                    _ => match record_cancelled(ctx, &job_id, &ledger, include_body) {
                        Ok(Admission::New) => Ended::NotStarted,
                        Ok(Admission::Repeat(row)) if row.state == State::Settled => {
                            Ended::Finished(Box::new(row))
                        }
                        Ok(_) => Ended::NotRecorded,
                        Err(error) => {
                            // Nothing was written, so a resend of the key is
                            // admitted as a new call instead of waiting.
                            log::warn!(
                                "a session stop could not record a cancelled step call: {error}"
                            );
                            Ended::NotRecorded
                        }
                    },
                };
                let _ = result_tx.send(ended);
                Response::success(job_id, serde_json::json!({}))
            }),
        );
        let edge = self.clone();
        let (writer, metrics) = (writer.clone(), metrics.clone());
        tokio::spawn(async move {
            let _response = ResponseTaskGuard::new(&metrics);
            let _ = await_executor_response(job, id).await;
            let (reply, outcome) = match result.await {
                Ok(Ended::NotStarted) => (
                    Ok(WriterFrame::from(step_order::not_started(
                        &frame,
                        &key,
                        "cancelled",
                    ))),
                    LedgerStopOutcome::Stopped,
                ),
                Ok(Ended::Finished(row)) => (
                    edge.finish_recorded_result(&frame.frame, &key, row.frame.as_ref())
                        .map(|replayed| {
                            let image_alt = frame
                                .body()
                                .ok()
                                .and_then(|body| body["arguments"]["path"].as_str());
                            attach::replay_frame(
                                replayed,
                                (!carrier).then(|| owner.reply_policy()),
                                image_alt,
                                row.tool_result_source,
                                row.outcome,
                            )
                        }),
                    LedgerStopOutcome::Settled,
                ),
                // This request never started anything. A result that says so
                // for its key would be about another call or not saved.
                Ok(Ended::NotRecorded) | Err(_) => (
                    Self::cancelled_frame(&frame.frame).map(WriterFrame::from),
                    LedgerStopOutcome::Stopped,
                ),
            };
            let _ = report.send(outcome);
            if let Ok(reply) = reply {
                let _ = send_reliable_writer_frame(
                    &writer,
                    &metrics,
                    reply,
                    "session-stopped step call",
                )
                .await;
            }
        });
        LedgerStop {
            request,
            confirmation,
        }
    }

    pub(in crate::subc) fn waiting_cancel_signal(
        &self,
        request: &subc_protocol::Frame,
    ) -> Option<PersistentCancelSignal> {
        let route = route_key(request.header.channel, request.header.epoch);
        self.waiting
            .lock()
            .unwrap()
            .get(&(route, request.header.corr))
            .map(|wait| wait.cancel.clone())
    }

    pub(in crate::subc) fn stop_waiting_for_owner(
        &self,
        owner: &cortexkit_role_tool_provider::stop_session::SessionKey,
    ) -> Vec<LedgerStop> {
        self.waiting
            .lock()
            .unwrap()
            .iter_mut()
            .filter_map(|(&request, wait)| {
                if wait.admission.stop_owner.as_ref() != Some(owner)
                    || wait
                        .terminal_claim
                        .load(std::sync::atomic::Ordering::SeqCst)
                    || !wait.cancel.cancel_once()
                {
                    return None;
                }
                let confirmation = if wait.undispatched.is_some() {
                    None
                } else {
                    let (report, confirmation) = tokio::sync::oneshot::channel();
                    wait.stop_report = Some(report);
                    Some(confirmation)
                };
                Some(LedgerStop {
                    request,
                    confirmation,
                })
            })
            .collect()
    }

    pub(super) fn stop_owns_wait(&self, frame: &subc_protocol::Frame) -> bool {
        let route = route_key(frame.header.channel, frame.header.epoch);
        self.waiting
            .lock()
            .unwrap()
            .get(&(route, frame.header.corr))
            .is_some_and(|wait| wait.stop_report.is_some())
    }

    pub(super) fn report_wait_stop(
        &self,
        frame: &subc_protocol::Frame,
        outcome: LedgerStopOutcome,
    ) -> bool {
        let route = route_key(frame.header.channel, frame.header.epoch);
        let report = self
            .waiting
            .lock()
            .unwrap()
            .get_mut(&(route, frame.header.corr))
            .and_then(|wait| wait.stop_report.take());
        if let Some(report) = report {
            let _ = report.send(outcome);
            true
        } else {
            false
        }
    }

    /// The flag is true only when the reply came from the stored terminal,
    /// not when AFT constructs a new cancellation or result-not-retained reply.
    pub(super) fn finish_recorded_result(
        &self,
        request: &subc_protocol::Frame,
        key: &crate::db::call_ledger::Key,
        recorded: Option<&crate::db::call_ledger::RecordedFrame>,
    ) -> Result<(subc_protocol::Frame, bool), SubcError> {
        let stopped = self.report_wait_stop(request, LedgerStopOutcome::Settled);
        if self.finish_waiting(request) && !stopped {
            return Self::cancelled_frame(request).map(|frame| (frame, false));
        }
        if let Some(recorded) = recorded {
            match Self::replay(request, recorded) {
                Ok(frame) => return Ok((frame, true)),
                Err(error) => log::warn!("call ledger replay could not rebuild terminal: {error}"),
            }
        } else {
            log::warn!("call ledger settled row has no retained terminal");
        }
        Self::replay(
            request,
            &crate::db::call_ledger::not_retained(key, "unknown"),
        )
        .map(|frame| (frame, false))
        .map_err(SubcError::FrameBuild)
    }
}
