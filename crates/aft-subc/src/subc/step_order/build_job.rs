//! Build-server jobs in the step gate.
//!
//! A `bash` call with `runon` copies its folder to a build server once. An
//! edit that lands after the copy is missing from the whole job, so such a call
//! waits much longer than others for earlier calls that may change files. A job
//! that still goes on before they finish says so in its answer. `program_job`
//! adds the jobs that a Code Mode program starts.

use super::*;
use crate::bash_background::EarlierStepCall;
use crate::blocking_wait::ReplyBudget;

/// The longest a job waits for earlier calls that may change files, counted
/// from its receipt. It waits no longer than other calls for the rest.
pub(super) const JOB_MAX_WAIT: Duration = Duration::from_secs(60);
/// How long a file reader waits for a command of its step when its caller
/// can't be told that it still waits. A runner without another limit gives up
/// after 120 seconds, and the read needs a part of them.
pub(super) const READER_MAX_WAIT: Duration = Duration::from_secs(100);

const KEEPALIVE_INTERVAL: Duration =
    Duration::from_millis(cortexkit_role_tool_provider::KEEPALIVE_INTERVAL_MS);

pub(super) struct Runon {
    explicit: bool,
    returns_files: bool,
}

impl Runon {
    pub(super) fn of(args: &Value) -> Self {
        let mut runon = Self {
            explicit: false,
            returns_files: false,
        };
        let Some(args) = args.as_object() else {
            return runon;
        };
        // Explicit runon is refused rather than falling back locally. Blank demands
        // are dropped by shell translation, and implicit routing may run locally.
        let mut demands = 0;
        for (key, value) in args {
            // Shell translation trims argument keys and accepts return_paths as JSON text.
            match key.trim() {
                "runon" => {
                    demands += 1;
                    runon.explicit =
                        demands == 1 && value.as_str().is_some_and(|text| !text.trim().is_empty());
                }
                "return_paths" => {
                    runon.returns_files |= match value {
                        Value::Null => false,
                        Value::Array(paths) => !paths.is_empty(),
                        Value::String(text) => serde_json::from_str::<[(); 0]>(text).is_err(),
                        _ => true,
                    };
                }
                _ => {}
            }
        }
        runon
    }

    pub(super) fn changes_local_files(&self) -> bool {
        !self.explicit || self.returns_files
    }
}

/// Whether the call copies its folder to a build server.
pub(super) fn is_job(frame: &DecodedFrame) -> bool {
    frame.body().is_ok_and(|body| {
        body.get("name")
            .and_then(Value::as_str)
            .and_then(crate::tool_gate::canonical_tool_name)
            == Some("bash")
            && Runon::of(body.get("arguments").unwrap_or(&Value::Null)).explicit
    })
}

/// When a waiting call goes on although earlier calls are unfinished.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    /// For earlier calls that change no files, and for every call that is not
    /// a build-server job.
    pub(super) other: Instant,
    /// For earlier calls that may change files.
    pub(super) writers: Instant,
    /// The same for a call that only reads files. It has no limit when its
    /// caller hears keepalives while it waits.
    pub(super) reader: Option<Instant>,
}

impl Limits {
    pub(super) fn of(frame: &DecodedFrame, owner: &RouteIdentity) -> Self {
        let received_at = frame.phase_trace.received_at();
        let other = Instant::from_std(received_at) + MAX_WAIT;
        // Leave a caller with a short deadline the time its answer needs.
        let reader = (!owner.call_keepalive).then(|| {
            let limit = received_at + READER_MAX_WAIT;
            let answer_by = frame
                .body()
                .ok()
                .filter(|body| body.get("deadline_ms").is_some())
                .map(|body| ReplyBudget::from_envelope(received_at, body).deadline);
            Instant::from_std(answer_by.map_or(limit, |by| limit.min(by))).max(other)
        });
        let writers = if is_job(frame) {
            let answer_by = frame
                .body()
                .map(|body| ReplyBudget::from_envelope(received_at, body).deadline);
            let limit = received_at + JOB_MAX_WAIT;
            Instant::from_std(answer_by.map_or(limit, |by| limit.min(by))).max(other)
        } else {
            other
        };
        Self {
            other,
            writers,
            reader,
        }
    }

    pub(super) fn next_for_reader(&self, now: Instant) -> Option<Instant> {
        if now < self.other {
            Some(self.other)
        } else {
            self.reader
        }
    }

    pub(super) fn next(&self, now: Instant) -> Instant {
        if now < self.other {
            self.other
        } else {
            self.writers
        }
    }
}

/// The earlier calls a job did not wait out, and the position of each.
#[derive(Default)]
pub(super) struct Overtaken {
    calls: Vec<(u32, Arc<EarlierStepCall>)>,
    /// The job has answered, or its route has closed.
    answered: bool,
}

impl Overtaken {
    pub(super) fn answered(&mut self) {
        self.answered = true;
    }

    fn is_needed(&self) -> bool {
        // A job that answered at its launch may copy its folder afterwards.
        // Its task then holds the calls too.
        self.calls
            .iter()
            .any(|(_, call)| !call.is_finished() && (!self.answered || Arc::strong_count(call) > 1))
    }
}

impl Registry {
    /// Whether a waiting call has reached the limit for every earlier call
    /// that still blocks it.
    pub(super) fn limit_reached(
        &self,
        key: &StepKey,
        earlier: &[u32],
        limits: Limits,
        now: Instant,
    ) -> bool {
        now >= limits.writers || (now >= limits.other && self.ready(key, earlier, false))
    }

    /// Remember the earlier calls that may still change files as a job goes on
    /// before them.
    pub(super) fn note_overtaken(&mut self, job: Request, key: &StepKey, earlier: &[u32]) {
        let calls: Vec<_> = earlier
            .iter()
            .filter(|&&index| !self.position_ready(key, index, false))
            .map(|&index| {
                let overtaken = EarlierStepCall::default();
                if let Some(task_id) = self
                    .calls
                    .values()
                    .filter(|call| call.index == index && &call.step == key)
                    .find_map(|call| call.local_task.as_deref())
                    .or_else(|| self.program_writer_task(key, index))
                {
                    overtaken.started_locally(task_id);
                }
                (index, Arc::new(overtaken))
            })
            .collect();
        self.overtaken.retain(|_, (_, record)| record.is_needed());
        if !calls.is_empty() {
            let answered = false;
            self.overtaken
                .insert(job, (key.clone(), Overtaken { calls, answered }));
        }
    }

    /// Tell the jobs that overtook this position when it is finished.
    pub(super) fn finish_overtaken(&mut self, key: &StepKey, index: u32) {
        if self.overtaken.is_empty() || !self.position_ready(key, index, false) {
            return;
        }
        for (step, record) in self.overtaken.values() {
            for (_, call) in record.calls.iter().filter(|(at, _)| *at == index) {
                if step == key {
                    call.finish();
                }
            }
        }
        self.overtaken.retain(|_, (_, record)| record.is_needed());
    }

    pub(super) fn local_shell_started(&mut self, request: Request, task_id: &str) {
        self.writer_started_locally(request, task_id);
        let Some(call) = self.calls.get_mut(&request).filter(|call| !call.job) else {
            return;
        };
        call.local_task = Some(task_id.into());
        let (index, step) = (call.index, call.step.clone());
        self.overtaken_started_locally(index, task_id, |at| at == &step);
    }

    pub(super) fn overtaken_started_locally(
        &self,
        index: u32,
        task_id: &str,
        in_step: impl Fn(&StepKey) -> bool,
    ) {
        for (_, record) in self.overtaken.values().filter(|(step, _)| in_step(step)) {
            for (_, overtaken) in record.calls.iter().filter(|(at, _)| *at == index) {
                overtaken.started_locally(task_id);
            }
        }
    }
}

impl StepOrder {
    /// The earlier calls that may still change files although this job, now
    /// about to start, no longer waits for them.
    pub(in crate::subc) fn overtaken_calls(
        &self,
        route: RouteChannel,
        corr: u64,
    ) -> Vec<Arc<EarlierStepCall>> {
        let registry = self.registry.lock().unwrap();
        registry
            .overtaken
            .get(&(route, corr))
            .map(|(_, record)| record.calls.iter().map(|(_, call)| call.clone()).collect())
            .unwrap_or_default()
    }

    /// Keep the caller of each waiting call from taking it for hung. The frame
    /// loop calls this on the same turns that release or stop those calls, so a
    /// stuck gate goes silent. `send` returns false when the frame could not be
    /// queued; it is then tried again on the next turn.
    pub(in crate::subc) fn send_keepalives(&self, mut send: impl FnMut(Frame) -> bool) {
        let now = Instant::now();
        let mut registry = self.registry.lock().unwrap();
        for (&(route, corr), waiter) in &mut registry.waiters {
            if !waiter.owner.call_keepalive || now < waiter.keepalive_at {
                continue;
            }
            let Ok(frame) = Frame::build(
                FrameType::Push,
                waiter.frame.frame.header.flags,
                route.channel,
                route.epoch,
                corr,
                cortexkit_role_tool_provider::keepalive_body().to_vec(),
            ) else {
                continue;
            };
            if send(frame) {
                waiter.keepalive_at = now + KEEPALIVE_INTERVAL;
            }
        }
        registry.send_personal_reader_keepalives(now, KEEPALIVE_INTERVAL, send);
    }
}

#[cfg(test)]
impl StepOrder {
    pub(in crate::subc) fn make_keepalive_due(&self, route: RouteChannel, corr: u64) {
        let mut registry = self.registry.lock().unwrap();
        let waiter = registry.waiters.get_mut(&(route, corr)).unwrap();
        waiter.keepalive_at = Instant::now();
    }
}

pub(super) fn first_keepalive(frame: &DecodedFrame) -> Instant {
    Instant::from_std(frame.phase_trace.received_at()) + KEEPALIVE_INTERVAL
}
