//! Build-server jobs that a Code Mode program starts.
//!
//! A program calls AFT over its own route and its calls carry no model step. A
//! job from it waits for the calls of the session the program works for that
//! may change files and that AFT received before the program's first call. The
//! program's own calls always arrive later, so it can't wait for itself.
//!
//! The job gets a step that stands for its program, so the gate holds and
//! releases it like a job of a model step. A position in that step is the
//! number under which the call arrived on this connection.

use super::*;
use subc_protocol::call_mode::CallMode;

/// Starts the message id of a program's step. The wire refuses this character
/// in message ids, so no model step can have the same key.
const PROGRAM: char = '\0';

/// A running call of a session that may change files, with or without a step.
pub(super) struct Writer {
    session: SessionKey,
    pub(super) order: u32,
    /// See `Call::job`.
    job: bool,
    pub(super) tool: Tool,
    /// See `Call::local_task`.
    local_task: Option<Box<str>>,
    /// Used when no `Call` or `Unrecorded` holds the request.
    pub(super) handoff: Handoff,
    /// The caller was told that the command goes on in the background.
    background: bool,
    /// When AFT may have lost sight of the call's end: its reply was handed
    /// off or held, or its route closed. It is forgotten a while after that.
    left: Option<Instant>,
}

/// The arrival number of the first call of the program that made this call.
fn program_start(owner: &RouteIdentity) -> Option<u64> {
    owner.run_owner.as_ref()?;
    owner.run_scope.get()?.first_call()
}

impl SessionKey {
    /// The routes of one session can have different principals.
    fn same_session(&self, other: &Self) -> bool {
        self.harness == other.harness && self.session == other.session
    }
}

impl StepKey {
    pub(super) fn is_program(&self) -> bool {
        self.1.starts_with(PROGRAM)
    }
}

impl Registry {
    pub(super) fn note_writer(&mut self, frame: &DecodedFrame, owner: &RouteIdentity) {
        let request = request(&frame.frame);
        let Ok(order) = u32::try_from(frame.phase_trace.arrival_order()) else {
            return;
        };
        if owner.call_mode == CallMode::Codemode || self.writers.contains_key(&request) {
            return;
        }
        let session = SessionKey::of(owner);
        let own = self
            .writers
            .values()
            .filter(|writer| writer.session.same_session(&session))
            .count();
        // Past the limits a program's jobs don't wait for the call.
        if self.writers.len() >= ACTIVE_CALLS || own >= ACTIVE_CALLS_PER_SESSION {
            return;
        }
        self.writers.insert(
            request,
            Writer {
                session,
                order,
                job: build_job::is_job(frame),
                tool: frame
                    .body()
                    .ok()
                    .map_or_else(Tool::default, Tool::from_body),
                local_task: None,
                handoff: Handoff::default(),
                background: false,
                left: None,
            },
        );
    }

    pub(super) fn expire_writers(&mut self, now: Instant) {
        self.writers
            .retain(|_, writer| writer.left.is_none_or(|at| now - at < RECENT_IDLE));
        shrink_sparse(&mut self.writers);
    }

    pub(super) fn writer_left(&mut self, request: Request, now: Instant) {
        if let Some(writer) = self.writers.get_mut(&request) {
            writer.left.get_or_insert(now);
        }
    }

    pub(super) fn close_writers(&mut self, route: RouteChannel, now: Instant) {
        for (_, writer) in self.writers.iter_mut().filter(|(at, _)| at.0 == route) {
            writer.left.get_or_insert(now);
        }
    }

    /// The call can no longer change files: release the program jobs that wait
    /// for it, and tell those that went on without it.
    pub(super) fn end_writer(&mut self, request: Request, now: Instant, why: Reason) -> bool {
        let Some(writer) = self.writers.remove(&request) else {
            return false;
        };
        let programs: std::collections::HashSet<_> = self
            .steps
            .keys()
            .chain(self.overtaken.values().map(|(step, _)| step))
            .filter(|step| step.is_program() && step.0.same_session(&writer.session))
            .cloned()
            .collect();
        for step in programs {
            self.settle_position(step.clone(), writer.order, now);
            self.observe_position(&step, writer.order, now, why);
            self.finish_overtaken(&step, writer.order);
        }
        true
    }

    /// The calls a job of this program waits for. A call that already runs in
    /// the background is not one of them.
    fn program_blockers(&self, owner: &RouteIdentity) -> Vec<u32> {
        let Some(start) = program_start(owner) else {
            return Vec::new();
        };
        let session = SessionKey::of(owner);
        let mut blockers: Vec<_> = self
            .writers
            .values()
            .filter(|writer| {
                u64::from(writer.order) < start
                    && !writer.background
                    && writer.session.same_session(&session)
            })
            .map(|writer| writer.order)
            .collect();
        blockers.sort_unstable();
        blockers
    }

    /// The place of a program's job in the step that stands for the program.
    pub(super) fn program_step(&self, job: &DecodedFrame, owner: &RouteIdentity) -> CallStep {
        let start = program_start(owner).unwrap_or(u64::MAX);
        CallStep::new(
            format!("{PROGRAM}{start}"),
            u32::try_from(job.phase_trace.arrival_order()).unwrap_or(u32::MAX),
            self.program_blockers(owner),
            Vec::new(),
        )
    }

    pub(super) fn program_writer_task(&self, step: &StepKey, order: u32) -> Option<&str> {
        self.writers
            .values()
            .find(|writer| step.is_program() && writer.order == order)?
            .local_task
            .as_deref()
    }

    pub(super) fn writer_started_locally(&mut self, request: Request, task_id: &str) {
        let Some(writer) = self.writers.get_mut(&request).filter(|writer| !writer.job) else {
            return;
        };
        writer.local_task = Some(task_id.into());
        let order = writer.order;
        self.overtaken_started_locally(order, task_id, StepKey::is_program);
    }
}

impl StepOrder {
    /// Whether this is a build-server job of a program that has earlier calls
    /// of its session to wait for.
    pub(in crate::subc) fn holds_program_job(
        &self,
        frame: &DecodedFrame,
        owner: &RouteIdentity,
    ) -> bool {
        build_job::is_job(frame)
            && !self
                .registry
                .lock()
                .unwrap()
                .program_blockers(owner)
                .is_empty()
    }

    /// Hold a program's job without a key. A keyed one first checks its key.
    pub(in crate::subc) fn admit_program_job(
        &self,
        frame: DecodedFrame,
        owner: &RouteIdentity,
    ) -> Result<(), DecodedFrame> {
        if !self.holds_program_job(&frame, owner) {
            return Err(frame);
        }
        let mut registry = self.registry.lock().unwrap();
        let args = frame.body().ok().and_then(|body| body.get("arguments"));
        let args = args.unwrap_or(&Value::Null);
        let writes = Runon::of(args).changes_local_files();
        let background = shell_starts_in_background(args);
        let step = registry.program_step(&frame, owner);
        let admission = Self::register(
            &mut registry,
            frame,
            owner,
            step,
            writes,
            background,
            None,
            true,
        );
        self.changed.notify_one();
        match admission {
            Admission::Wait => Ok(()),
            Admission::Ready(frame) | Admission::Invalid(frame, _) => Err(frame),
        }
    }

    /// As `handoff`, for a command whose caller was told that it goes on in
    /// the background.
    pub(in crate::subc) fn moved_to_background(&self, route: RouteChannel, corr: u64) {
        if let Some(writer) = self
            .registry
            .lock()
            .unwrap()
            .writers
            .get_mut(&(route, corr))
        {
            writer.background = true;
        }
        self.handoff(route, corr);
    }

    /// The call's caller got an answer that says the result comes later.
    pub(in crate::subc) fn held(&self, route: RouteChannel, corr: u64) {
        self.registry
            .lock()
            .unwrap()
            .writer_left((route, corr), Instant::now());
    }
}
