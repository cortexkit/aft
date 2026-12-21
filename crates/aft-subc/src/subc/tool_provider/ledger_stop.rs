use super::{LedgerEdge, LedgerStop, LedgerStopOutcome};
use crate::subc::{route_key, PersistentCancelSignal, SubcError};

impl LedgerEdge {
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
