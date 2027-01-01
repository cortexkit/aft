//! File readers wait for replies, not for background work to stop.

use super::*;
use tokio::sync::oneshot;

pub(super) struct PersonalReader {
    earlier: Vec<u32>,
    limits: Limits,
    bytes: usize,
    request: RequestFrameMeta,
    keepalive: bool,
}

impl PersonalReader {
    pub(super) fn new(earlier: Vec<u32>, limits: Limits, frame: &DecodedFrame) -> Self {
        Self {
            earlier,
            limits,
            bytes: frame.frame.body.len(),
            request: meta(frame),
            keepalive: limits.reader.is_none(),
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.earlier.capacity() * size_of::<u32>()
    }
}

pub(super) struct WaitingPersonalReader {
    pub(super) step: StepKey,
    reader: PersonalReader,
    ready: oneshot::Sender<()>,
    keepalive_at: Instant,
}

impl WaitingPersonalReader {
    pub(super) fn next_deadline(&self, now: Instant) -> Option<Instant> {
        self.reader.limits.next_for_reader(now)
    }

    pub(super) fn retained_bytes(&self) -> usize {
        self.reader.retained_bytes()
            + self.step.1.capacity()
            + self.step.0.principal.capacity()
            + self.step.0.harness.capacity()
            + self.step.0.session.capacity()
    }
}

impl StepOrder {
    /// Ask the host without holding the gate. The approved read waits here,
    /// without occupying an executor lane that its earlier writer may need.
    pub(in crate::subc) fn wait_for_personal_reader(
        &self,
        route: RouteChannel,
        corr: u64,
        permission_wait: Duration,
    ) -> Option<oneshot::Receiver<()>> {
        let mut registry = self.registry.lock().unwrap();
        let request = (route, corr);
        let call = registry.calls.get_mut(&request)?;
        let step = call.step.clone();
        let mut reader = call.personal_reader.take()?;
        reader.limits.other += permission_wait;
        reader.limits.reader = reader.limits.reader.map(|limit| limit + permission_wait);
        let now = Instant::now();
        if registry
            .release_reason(&step, &reader.earlier, FileAccess::Read, reader.limits, now)
            .is_some()
            || !registry.can_wait_personal_reader(&step.0, reader.bytes)
        {
            return None;
        }
        let (ready, wait) = oneshot::channel();
        registry.personal_readers.insert(
            request,
            WaitingPersonalReader {
                step,
                reader,
                ready,
                keepalive_at: now,
            },
        );
        self.changed.notify_one();
        Some(wait)
    }
}

impl Registry {
    fn can_wait_personal_reader(&self, session: &SessionKey, bytes: usize) -> bool {
        let mut local = 0;
        let (mut local_bytes, mut total_bytes) = (bytes, bytes);
        for waiter in self.personal_readers.values() {
            total_bytes += waiter.reader.bytes;
            if &waiter.step.0 == session {
                local += 1;
                local_bytes += waiter.reader.bytes;
            }
        }
        self.personal_readers.len() < WAITERS
            && local < READER_WAITERS_PER_SESSION
            && local_bytes <= WAITER_BYTES_PER_SESSION
            && total_bytes <= WAITER_BYTES
    }

    pub(super) fn release_personal_readers(&mut self, now: Instant) {
        let ready: Vec<_> = self
            .personal_readers
            .iter()
            .filter_map(|(&request, waiter)| {
                (waiter.ready.is_closed()
                    || self
                        .release_reason(
                            &waiter.step,
                            &waiter.reader.earlier,
                            FileAccess::Read,
                            waiter.reader.limits,
                            now,
                        )
                        .is_some())
                .then_some(request)
            })
            .collect();
        for request in ready {
            if let Some(waiter) = self.personal_readers.remove(&request) {
                let _ = waiter.ready.send(());
            }
        }
    }

    pub(super) fn send_personal_reader_keepalives(
        &mut self,
        now: Instant,
        interval: Duration,
        mut send: impl FnMut(Frame) -> bool,
    ) {
        for (&(route, corr), waiter) in &mut self.personal_readers {
            if !waiter.reader.keepalive || now < waiter.keepalive_at {
                continue;
            }
            let Ok(frame) = Frame::build_with_version(
                waiter.reader.request.ver,
                FrameType::Push,
                waiter.reader.request.flags,
                route.channel,
                route.epoch,
                corr,
                cortexkit_role_tool_provider::keepalive_body().to_vec(),
            ) else {
                continue;
            };
            if send(frame) {
                waiter.keepalive_at = now + interval;
            }
        }
    }
}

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
