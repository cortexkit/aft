//! File readers wait for replies, not for background work to stop.

use super::*;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum ReaderPosition {
    Ready,
    Missing,
    Writer,
}

impl Registry {
    pub(super) fn reader_position(&self, key: &StepKey, index: u32) -> ReaderPosition {
        let position = self.steps.get(key).and_then(|step| step.active.get(&index));
        if position.is_some_and(|at| at.writers > at.answered_writers) {
            return ReaderPosition::Writer;
        }
        let mut arrived = position.is_some();
        for entry in self.unrecorded.values() {
            if entry.index == index && &entry.step == key {
                if entry.writes && !entry.handoff.answered {
                    return ReaderPosition::Writer;
                }
                arrived = true;
            }
        }
        if arrived || self.position_finished(key, index) {
            ReaderPosition::Ready
        } else {
            ReaderPosition::Missing
        }
    }

    pub(super) fn release_reason(
        &self,
        key: &StepKey,
        earlier: &[u32],
        access: FileAccess,
        limits: Limits,
        now: Instant,
    ) -> Option<Reason> {
        if access != FileAccess::Read {
            return if self.ready(key, earlier, access == FileAccess::Write) {
                Some(Reason::Ready)
            } else {
                self.limit_reached(key, earlier, limits, now)
                    .then_some(Reason::Deadline)
            };
        }
        let mut missing = false;
        let mut writing = false;
        for &index in earlier {
            match self.reader_position(key, index) {
                ReaderPosition::Ready => {}
                ReaderPosition::Missing => missing = true,
                ReaderPosition::Writer => writing = true,
            }
        }
        if writing {
            // An answer with the file as it is now helps the caller more than
            // a call that its caller gives up.
            limits
                .reader
                .is_some_and(|limit| now >= limit)
                .then_some(Reason::Deadline)
        } else if missing {
            (now >= limits.other).then_some(Reason::MissingEarlier)
        } else {
            Some(Reason::Ready)
        }
    }

    pub(super) fn answer_handoff(&mut self, request: Request, now: Instant) -> bool {
        if let Some(call) = self.calls.get_mut(&request) {
            if !call.writes || call.handoff.answered {
                return false;
            }
            call.handoff.answered = true;
            let (step, index) = (call.step.clone(), call.index);
            self.steps
                .get_mut(&step)
                .unwrap()
                .active
                .get_mut(&index)
                .unwrap()
                .answered_writers += 1;
            self.observe_position(&step, index, now, Reason::HandoffReply);
            true
        } else if let Some(entry) = self.unrecorded.get_mut(&request) {
            if !entry.writes || entry.handoff.answered {
                return false;
            }
            entry.handoff.answered = true;
            let (step, index) = (entry.step.clone(), entry.index);
            self.observe_position(&step, index, now, Reason::HandoffReply);
            true
        } else {
            false
        }
    }

    /// An unrecorded write can expire even if no new frame arrives to wake the gate.
    pub(super) fn reader_expiry(&self) -> Option<Instant> {
        if !self.waiters.values().any(|waiter| waiter.reads_only) {
            return None;
        }
        self.unrecorded
            .values()
            .filter(|entry| entry.writes && !entry.handoff.answered)
            .map(|entry| entry.touched + RECENT_IDLE)
            .min()
    }
}
