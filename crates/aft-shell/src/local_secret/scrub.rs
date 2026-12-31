//! In-memory, agent-session output masks. Registration is a barrier before release.

use super::refusal::Refusal;
use secret_rules::scrub::{MatcherSet, Scrubber};
use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Sessions {
    sessions: Mutex<HashMap<String, Arc<Mutex<Session>>>>,
    pipes: Mutex<HashMap<String, Arc<PipeReaders>>>,
    #[cfg(unix)]
    detached_drain: Mutex<HashMap<String, Instant>>,
    #[cfg(unix)]
    reply_masked_sessions: std::sync::atomic::AtomicUsize,
    withheld: Arc<Mutex<HashSet<String>>>,
}

struct PipeReaders {
    remaining: std::sync::atomic::AtomicUsize,
    stop: AtomicBool,
    deadline: OnceLock<Instant>,
    expired: AtomicBool,
    /// A reader could not read the pipe or save what it read.
    failed: AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PipeDrain {
    Pending,
    Complete,
    Expired,
    Failed,
}

impl PipeDrain {
    /// Why the saved output may lack a part, once the drain has ended.
    pub(crate) fn gap(self) -> Option<&'static str> {
        match self {
            Self::Pending | Self::Complete => None,
            Self::Expired => {
                Some("Piped output may be incomplete: output drain deadline expired before EOF")
            }
            Self::Failed => {
                Some("Piped output may be incomplete: output capture failed before EOF")
            }
        }
    }
}

struct Session {
    ended: bool,
    masks: Scrubber,
    scope: Option<subc_protocol::scope::ScopeStamp>,
    sinks: Vec<Weak<Mutex<SinkState>>>,
    #[cfg(unix)]
    detached: detached::SessionReaders,
    #[cfg(unix)]
    reply_masks: Option<crate::log_redact::LocalOutputMasks>,
}

struct SinkState {
    scrubber: Scrubber,
    finished: bool,
    retired_tail: Vec<u8>,
    task_id: Option<String>,
}

/// One stream's state; stdout and stderr never share a pending tail.
#[derive(Clone)]
pub struct Sink {
    state: Arc<Mutex<SinkState>>,
    session: Arc<Mutex<Session>>,
    withheld: Arc<Mutex<HashSet<String>>>,
}

impl Sessions {
    fn session(&self, id: &str) -> Arc<Mutex<Session>> {
        self.sessions
            .lock()
            .unwrap()
            .entry(id.to_owned())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Session {
                    ended: false,
                    masks: Scrubber::new(vec![]).expect("empty masks"),
                    scope: None,
                    sinks: vec![],
                    #[cfg(unix)]
                    detached: detached::SessionReaders::default(),
                    #[cfg(unix)]
                    reply_masks: None,
                }))
            })
            .clone()
    }

    /// Attach before spawn or before accepting the first remote output byte.
    pub fn sink(&self, session_id: &str) -> Option<Sink> {
        let session = self.session(session_id);
        let mut owner = session.lock().unwrap();
        let state = Arc::new(Mutex::new(SinkState {
            scrubber: owner.masks.clone(),
            finished: false,
            retired_tail: vec![],
            task_id: None,
        }));
        owner.sinks.retain(|sink| sink.strong_count() != 0);
        owner.sinks.push(Arc::downgrade(&state));
        drop(owner);
        Some(Sink {
            state,
            session,
            withheld: Arc::clone(&self.withheld),
        })
    }

    pub(crate) fn task_sink(&self, session_id: &str, task_id: &str) -> Option<Sink> {
        let sink = self.sink(session_id)?;
        let mut state = sink.state.lock().unwrap();
        state.task_id = Some(task_id.to_owned());
        if self.output_withheld(task_id) {
            state.scrubber.suppress();
        }
        drop(state);
        Some(sink)
    }

    pub(crate) fn output_withheld(&self, task_id: &str) -> bool {
        self.withheld.lock().unwrap().contains(task_id)
    }

    /// The broker calls this before releasing a password, not from a helper.
    /// Success means every attached live stream has installed the new mask.
    pub fn register(
        &self,
        session_id: &str,
        scope: &subc_protocol::scope::ScopeStamp,
        request_id: &str,
        value: &[u8],
    ) -> Result<String, Refusal<'static>> {
        self.register_before_release(session_id, scope, request_id, value, None, |_| Ok(()))
    }

    pub(crate) fn register_before_release(
        &self,
        session_id: &str,
        scope: &subc_protocol::scope::ScopeStamp,
        request_id: &str,
        value: &[u8],
        session_dir: Option<&std::path::Path>,
        revoke: impl FnOnce(&std::path::Path) -> io::Result<()>,
    ) -> Result<String, Refusal<'static>> {
        let refused = || Refusal::SecretNotMaskable;
        if !matches!(
            scope.kind,
            subc_protocol::scope::ScopeKind::Head | subc_protocol::scope::ScopeKind::Worker
        ) || !valid_mask_id(request_id)
        {
            return Err(refused());
        }
        let label = format!("local-{request_id}");
        let matcher = MatcherSet::local(&label, value).map_err(|_| refused())?;
        let session = self.session(session_id);
        let mut owner = session.lock().map_err(|_| refused())?;
        if owner.ended
            || owner
                .scope
                .as_ref()
                .is_some_and(|old| old.owner != scope.owner || old.scope_ref != scope.scope_ref)
        {
            return Err(refused());
        }
        let mut masks = owner.masks.clone();
        masks.install(matcher.clone()).map_err(|_| refused())?;
        let live = owner
            .sinks
            .iter()
            .filter_map(Weak::upgrade)
            .collect::<Vec<_>>();
        let mut guards = live
            .iter()
            .map(|sink| sink.lock().map_err(|_| refused()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut updates = Vec::with_capacity(guards.len());
        for sink in &guards {
            let mut updated = sink.scrubber.clone();
            if !sink.finished {
                updated.install(matcher.clone()).map_err(|_| refused())?;
            }
            updates.push(updated);
        }
        #[cfg(unix)]
        {
            // A shutdown checkpoint must not get between invalidation and
            // the installation of the value in the readers we still own.
            owner
                .detached
                .revoke_restart_previews(session_dir, revoke)
                .map_err(|_| refused())?;
            owner
                .detached
                .register(request_id, value)
                .map_err(|_| refused())?;
        }
        #[cfg(not(unix))]
        let _ = (session_dir, revoke);
        for (sink, updated) in guards.iter_mut().zip(updates) {
            if updated.is_suppressed() {
                if let Some(id) = &sink.task_id {
                    self.withheld.lock().unwrap().insert(id.clone());
                }
            }
            sink.scrubber = updated;
        }
        owner.masks = masks;
        owner.scope = Some(scope.clone());
        #[cfg(unix)]
        {
            // Replies mask exact values, including their literal encodings.
            // The streaming matcher on disk additionally
            // recognizes spellings such as base64 with interleaved whitespace.
            let first = owner.reply_masks.is_none();
            owner
                .reply_masks
                .get_or_insert_with(Default::default)
                .install(matcher.patterns());
            if first {
                self.reply_masked_sessions.fetch_add(1, Ordering::Release);
            }
        }
        Ok(label)
    }

    #[cfg(unix)]
    pub(crate) fn reply_masks(&self, session_id: &str) -> crate::log_redact::LocalOutputMasks {
        if self.reply_masked_sessions.load(Ordering::Acquire) == 0 {
            return Default::default();
        }
        let session = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .cloned();
        session
            .and_then(|session| {
                session
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .reply_masks
                    .clone()
            })
            .unwrap_or_default()
    }

    /// Session teardown wipes all masks, including copies in live readers.
    pub fn end(&self, session_id: &str) {
        if let Some(session) = self.sessions.lock().unwrap().get(session_id) {
            let mut owner = session.lock().unwrap();
            if owner.ended {
                return;
            }
            owner.ended = true;
            owner.scope = None;
            owner.masks = Scrubber::new(vec![]).unwrap();
            #[cfg(unix)]
            owner.detached.clear();
            #[cfg(unix)]
            if owner.reply_masks.take().is_some() {
                self.reply_masked_sessions.fetch_sub(1, Ordering::Release);
            }
            for state in owner.sinks.iter().filter_map(Weak::upgrade) {
                let mut state = state.lock().unwrap();
                state.retired_tail = state.scrubber.finish();
                state.scrubber = Scrubber::new(vec![]).unwrap();
            }
        }
    }

    pub fn clear(&self) {
        for readers in self.pipes.lock().unwrap().values() {
            readers.stop.store(true, Ordering::Release);
        }
        let ids = self
            .sessions
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for id in ids {
            self.end(&id);
        }
    }

    #[cfg(unix)]
    pub(crate) fn forget_detached_readers(&self) {
        for session in self.sessions.lock().unwrap().values() {
            session.lock().unwrap().detached.clear();
        }
    }

    pub(crate) fn scope_stamps(&self) -> Vec<subc_protocol::scope::ScopeStamp> {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter_map(|session| {
                let owner = session.lock().unwrap();
                (!owner.ended).then(|| owner.scope.clone()).flatten()
            })
            .collect()
    }

    pub(crate) fn end_scope(&self, scope: &subc_protocol::scope::ScopeStamp) {
        if !matches!(
            scope.kind,
            subc_protocol::scope::ScopeKind::Head | subc_protocol::scope::ScopeKind::Worker
        ) {
            return;
        }
        let ids = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, session)| {
                session
                    .lock()
                    .unwrap()
                    .scope
                    .as_ref()
                    .is_some_and(|registered| {
                        registered.owner == scope.owner && registered.scope_ref == scope.scope_ref
                    })
                    .then(|| id.clone())
            })
            .collect::<Vec<_>>();
        for id in ids {
            self.end(&id);
        }
    }

    #[cfg(test)]
    pub(crate) fn has_pipe_capture(&self, task_id: &str) -> bool {
        self.pipes.lock().unwrap().contains_key(task_id)
    }

    /// Begin draining once, then poll for both readers to flush. Keep the
    /// result until the task records its exit so concurrent polls all see expiry.
    pub(crate) fn poll_pipe_drain(&self, task_id: &str, grace: Duration) -> PipeDrain {
        const READER_SETTLE: Duration = Duration::from_secs(1);
        let pipes = self.pipes.lock().unwrap();
        let Some(readers) = pipes.get(task_id) else {
            return PipeDrain::Complete;
        };
        if readers.remaining.load(Ordering::Acquire) != 0 {
            let deadline = *readers.deadline.get_or_init(|| Instant::now() + grace);
            if Instant::now() < deadline + READER_SETTLE {
                return PipeDrain::Pending;
            }
            readers.expired.store(true, Ordering::Release);
            if !readers.stop.swap(true, Ordering::AcqRel) {
                crate::slog_warn!("output mask reader did not settle before drain deadline");
            }
        }
        if readers.failed.load(Ordering::Acquire) {
            PipeDrain::Failed
        } else if readers.expired.load(Ordering::Acquire) {
            PipeDrain::Expired
        } else {
            PipeDrain::Complete
        }
    }

    #[cfg(test)]
    pub(crate) fn finish_pipe_drain(&self, task_id: &str, grace: Duration) -> PipeDrain {
        loop {
            match self.poll_pipe_drain(task_id, grace) {
                PipeDrain::Pending => std::thread::sleep(Duration::from_millis(10)),
                outcome => return outcome,
            }
        }
    }

    pub(crate) fn retire_pipe_capture(&self, task_id: &str) {
        #[cfg(unix)]
        self.detached_drain.lock().unwrap().remove(task_id);
        if let Some(readers) = self.pipes.lock().unwrap().remove(task_id) {
            readers.stop.store(true, Ordering::Release);
        }
    }

    #[cfg(unix)]
    pub(crate) fn detached_drain_elapsed(&self, task_id: &str) -> Duration {
        let mut deadlines = self.detached_drain.lock().unwrap();
        deadlines
            .entry(task_id.to_owned())
            .or_insert_with(Instant::now)
            .elapsed()
    }

    /// Return write ends for the child's spawn. Only AFT's readers ever write
    /// saved stdout/stderr, including during process teardown.
    pub(crate) fn pipe_output(
        &self,
        session_id: &str,
        task_id: &str,
        stdout: std::fs::File,
        stderr: std::fs::File,
    ) -> io::Result<(std::fs::File, std::fs::File)> {
        #[cfg(unix)]
        let [(read_out, write_out), (read_err, write_err)] =
            crate::process_spawn::with_spawn_lock(|_| {
                Ok::<_, io::Error>([output_pipe()?, output_pipe()?])
            })?;
        #[cfg(not(unix))]
        let [(read_out, write_out), (read_err, write_err)] = [output_pipe()?, output_pipe()?];
        let readers = Arc::new(PipeReaders {
            remaining: std::sync::atomic::AtomicUsize::new(2),
            stop: AtomicBool::new(false),
            deadline: OnceLock::new(),
            expired: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        });
        let out_sink = self
            .task_sink(session_id, task_id)
            .ok_or_else(|| io::Error::other("output masking disabled"))?;
        let err_sink = self
            .task_sink(session_id, task_id)
            .ok_or_else(|| io::Error::other("output masking disabled"))?;
        start_pipe_reader(read_out, stdout, out_sink, Arc::clone(&readers))?;
        if let Err(error) = start_pipe_reader(read_err, stderr, err_sink, Arc::clone(&readers)) {
            readers.stop.store(true, Ordering::Release);
            return Err(error);
        }
        self.pipes
            .lock()
            .unwrap()
            .insert(task_id.to_owned(), readers);
        Ok((write_out, write_err))
    }
}

fn valid_mask_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(unix)]
mod detached;
#[cfg(all(unix, feature = "test-support"))]
pub use detached::last_reader_pid_for_test;
#[cfg(all(unix, test))]
pub(crate) use detached::LAST_READER_PID;
#[cfg(unix)]
pub(crate) use detached::{LaunchMasks, ReaderProcess};

impl Sink {
    fn record_withheld(&self, state: &SinkState) {
        if state.scrubber.is_suppressed() {
            if let Some(id) = &state.task_id {
                self.withheld.lock().unwrap().insert(id.clone());
            }
        }
    }

    pub(crate) fn suppress_after_interruption(&self) {
        let mut state = self.state.lock().unwrap();
        if !state.scrubber.is_empty() {
            state.scrubber.suppress();
            self.record_withheld(&state);
        }
    }

    /// Keep scrubbing and writing under one lock, so registration cannot return
    /// while a reader still has an unmasked chunk waiting to be written.
    pub fn write(&self, output: &mut impl Write, chunk: &[u8]) -> io::Result<()> {
        // Teardown may race a reader that already obtained a chunk. Retired
        // streams must not write that chunk after their masks were wiped.
        let owner = self
            .session
            .lock()
            .map_err(|_| io::Error::other("session mask lock poisoned"))?;
        if owner.ended {
            return Ok(());
        }
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("output mask lock poisoned"))?;
        if state.finished {
            return Err(io::Error::other("output mask already finished"));
        }
        self.record_withheld(&state);
        write_masked(&mut state.scrubber, output, chunk)
    }

    pub fn finish(&self, output: &mut impl Write) -> io::Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| io::Error::other("output mask lock poisoned"))?;
        if !state.finished {
            self.record_withheld(&state);
            output.write_all(&std::mem::take(&mut state.retired_tail))?;
            output.write_all(&state.scrubber.finish())?;
            output.flush()?;
            state.finished = true;
        }
        Ok(())
    }

    pub fn ended(&self) -> bool {
        self.session.lock().unwrap().ended
    }
}

pub(super) fn write_masked(
    scrubber: &mut Scrubber,
    output: &mut impl Write,
    chunk: &[u8],
) -> io::Result<()> {
    if scrubber.is_suppressed() {
        Ok(())
    } else if scrubber.is_empty() {
        output.write_all(chunk)
    } else {
        output.write_all(&scrubber.push(chunk))
    }
}

fn start_pipe_reader(
    mut input: std::fs::File,
    mut output: std::fs::File,
    sink: Sink,
    readers: Arc<PipeReaders>,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("aft-output-mask".into())
        .spawn(move || {
            use std::io::Read;
            let mut chunk = zeroize::Zeroizing::new([0u8; 8192]);
            let result = (|| -> io::Result<()> {
                loop {
                    if readers.stop.load(Ordering::Acquire) || sink.ended() {
                        break;
                    }
                    if readers
                        .deadline
                        .get()
                        .is_some_and(|deadline| Instant::now() >= *deadline)
                    {
                        readers.expired.store(true, Ordering::Release);
                        break;
                    }
                    if !pipe_readable(&input)? {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        continue;
                    }
                    match input.read(&mut chunk[..]) {
                        Ok(0) => break,
                        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
                        Ok(n) => sink.write(&mut output, &chunk[..n])?,
                        Err(error)
                            if error.kind() == io::ErrorKind::Interrupted
                                || error.kind() == io::ErrorKind::WouldBlock =>
                        {
                            continue
                        }
                        Err(error) => return Err(error),
                    }
                }
                Ok(())
            })();
            drop(input);
            let tail = sink.finish(&mut output);
            if result.is_err() || tail.is_err() {
                readers.failed.store(true, Ordering::Release);
                crate::slog_warn!("output mask reader stopped with an I/O error");
            }
            readers.remaining.fetch_sub(1, Ordering::Release);
        })?;
    Ok(())
}

/// Creates the pipe that carries a task's raw, unmasked output. Where the
/// platform offers `pipe2`, both ends are close-on-exec from the moment they
/// exist, so a child forked by another thread at any time cannot inherit them.
/// macOS has no `pipe2`: there `output_pipe` sets close-on-exec afterwards,
/// and its caller holds the process-start lock so no fork can happen between.
#[cfg(unix)]
fn raw_output_pipe() -> io::Result<[std::os::fd::OwnedFd; 2]> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let mut fds = [-1; 2];
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    let created = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    let created = unsafe { libc::pipe(fds.as_mut_ptr()) };
    if created != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { [OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])] })
}

#[cfg(unix)]
pub(super) fn output_pipe() -> io::Result<(std::fs::File, std::fs::File)> {
    let [read, write] = raw_output_pipe()?;
    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
    for fd in [&read, &write] {
        use std::os::fd::AsRawFd;
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((std::fs::File::from(read), std::fs::File::from(write)))
}

#[cfg(unix)]
fn pipe_readable(input: &std::fs::File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    let mut poll = libc::pollfd {
        fd: input.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    if unsafe { libc::poll(&mut poll, 1, 0) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(poll.revents != 0)
}

#[cfg(windows)]
fn output_pipe() -> io::Result<(std::fs::File, std::fs::File)> {
    use std::os::windows::io::FromRawHandle;
    let mut read = std::ptr::null_mut();
    let mut write = std::ptr::null_mut();
    if unsafe {
        windows_sys::Win32::System::Pipes::CreatePipe(&mut read, &mut write, std::ptr::null(), 0)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe {
        (
            std::fs::File::from_raw_handle(read),
            std::fs::File::from_raw_handle(write),
        )
    })
}

#[cfg(windows)]
fn pipe_readable(input: &std::fs::File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    let mut available = 0;
    if unsafe {
        windows_sys::Win32::System::Pipes::PeekNamedPipe(
            input.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE as i32) {
            return Ok(true);
        }
        return Err(error);
    }
    Ok(available != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use subc_protocol::scope::{ScopeKind, ScopeStamp};
    const ID: &str = "0123456789abcdef0123456789abcdef";
    const PASSWORD: &[u8] = b"session-password-987";

    #[cfg(unix)]
    fn close_on_exec(fd: &impl std::os::fd::AsRawFd) -> bool {
        let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(flags, -1, "{}", io::Error::last_os_error());
        flags & libc::FD_CLOEXEC != 0
    }

    // The pipe carries unmasked output. Where the process-start lock does not
    // run (Linux and the other pipe2 platforms), the bare creation result must
    // already be close-on-exec: setting it later leaves a window in which a
    // fork on another thread inherits the raw stream.
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    #[test]
    fn raw_output_pipe_ends_are_close_on_exec_when_created() {
        let [read, write] = raw_output_pipe().unwrap();
        assert!(close_on_exec(&read), "read end inheritable at creation");
        assert!(close_on_exec(&write), "write end inheritable at creation");
    }

    #[cfg(unix)]
    #[test]
    fn output_pipe_ends_are_close_on_exec() {
        let (read, write) = output_pipe().unwrap();
        assert!(close_on_exec(&read), "read end inheritable");
        assert!(close_on_exec(&write), "write end inheritable");
    }

    fn scope() -> ScopeStamp {
        serde_json::from_value(serde_json::json!({
            "owner": {"kind":"reserved", "module_id":"prefrontal-core"},
            "ref":"scrub-head", "scope_epoch":7, "kind":"head", "owner_authorized":true
        }))
        .unwrap()
    }

    #[test]
    fn local_secret_scrub_install_covers_existing_and_later_sinks_but_not_other_sessions() {
        let sessions = Sessions::default();
        let early = sessions.sink("agent").unwrap();
        let other = sessions.sink("other").unwrap();
        let label = sessions.register("agent", &scope(), ID, PASSWORD).unwrap();
        assert_eq!(label, format!("local-{ID}"));
        assert!(secret_rules::placeholder::is_label(&label));
        for sink in [early, sessions.sink("agent").unwrap()] {
            let mut out = vec![];
            sink.write(&mut out, &PASSWORD[..5]).unwrap();
            sink.write(&mut out, &PASSWORD[5..]).unwrap();
            assert!(out.is_empty());
            sink.finish(&mut out).unwrap();
            assert_eq!(out, secret_rules::scrub::placeholder_for(&label));
        }
        let mut out = vec![];
        other.write(&mut out, PASSWORD).unwrap();
        assert_eq!(out, PASSWORD);
    }

    #[test]
    fn local_secret_scrub_refuses_release_if_any_live_sink_cannot_install() {
        let sessions = Sessions::default();
        let sink = sessions.sink("agent").unwrap();
        let state = Arc::clone(&sink.state);
        let _ = std::thread::spawn(move || {
            let _guard = state.lock().unwrap();
            panic!("poison sink");
        })
        .join();
        assert!(matches!(
            sessions.register("agent", &scope(), ID, PASSWORD),
            Err(Refusal::SecretNotMaskable)
        ));
        assert!(sessions.session("agent").lock().unwrap().masks.is_empty());
        for invalid in [
            "",
            "ABCDEF0123456789abcdef0123456789ab",
            "0123456789abcdef0123456789abcdeg",
        ] {
            assert!(sessions
                .register("other", &scope(), invalid, PASSWORD)
                .is_err());
        }
    }

    #[test]
    fn local_secret_scrub_no_masks_is_unbuffered_and_byte_identical() {
        let sessions = Sessions::default();
        let sink = sessions.sink("agent").unwrap();
        let bytes = b"\0\xff\r\nplaintext";
        let mut out = vec![];
        sink.write(&mut out, bytes).unwrap();
        assert_eq!(out, bytes);
        sink.finish(&mut out).unwrap();
        assert_eq!(out, bytes);
    }

    #[test]
    fn local_secret_scrub_scope_end_not_route_close_or_epoch_rebind_drops_masks() {
        let registry = crate::bash_background::BgTaskRegistry::default();
        registry.set_local_secret_scrubbing(true);
        let head = scope();
        registry
            .register_local_secret_mask("agent", &head, ID, PASSWORD)
            .unwrap();
        registry.record_live_delivery_session("agent");
        registry.clear_live_delivery_sessions();
        #[cfg(unix)]
        registry.revoke_secret_authorization(&head);
        let mut rebound = head.clone();
        rebound.scope_epoch += 1;
        let mut run = head.clone();
        run.kind = ScopeKind::Ephemeral;
        run.scope_ref = "agent-run".into();
        registry.kill_scope(&run);
        let sink = registry
            .local_secret_output_sink("agent", "test-output")
            .unwrap();
        let mut out = vec![];
        sink.write(&mut out, PASSWORD).unwrap();
        sink.finish(&mut out).unwrap();
        assert_eq!(
            out,
            secret_rules::scrub::placeholder_for(&format!("local-{ID}"))
        );
        registry.kill_scope(&rebound);
        assert!(registry.live_scope_stamps().is_empty());
        let sink = registry
            .local_secret_output_sink("agent", "test-output")
            .unwrap();
        let mut out = vec![];
        sink.write(&mut out, PASSWORD).unwrap();
        assert!(out.is_empty());
        assert!(sink.state.lock().unwrap().scrubber.is_empty());
        assert!(registry
            .register_local_secret_mask("agent", &head, ID, PASSWORD)
            .is_err());
    }

    #[test]
    fn local_secret_scrub_pipe_output_flushes_tail_and_masks_both_streams() {
        use std::io::Read;
        let sessions = Sessions::default();
        let mut stdout = tempfile::tempfile().unwrap();
        let mut stderr = tempfile::tempfile().unwrap();
        let (mut out, mut err) = sessions
            .pipe_output(
                "agent",
                "task",
                stdout.try_clone().unwrap(),
                stderr.try_clone().unwrap(),
            )
            .unwrap();
        sessions.register("agent", &scope(), ID, PASSWORD).unwrap();
        for writer in [&mut out, &mut err] {
            writer.write_all(&PASSWORD[..5]).unwrap();
            writer.write_all(&PASSWORD[5..]).unwrap();
            writer.write_all(b" tail").unwrap();
        }
        drop((out, err));
        assert_eq!(
            sessions.finish_pipe_drain("task", Duration::from_secs(6)),
            PipeDrain::Complete
        );
        use std::io::{Seek, SeekFrom};
        for file in [&mut stdout, &mut stderr] {
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut bytes = vec![];
            file.read_to_end(&mut bytes).unwrap();
            assert_eq!(
                bytes,
                format!("{{{{ck-secret:local-{ID}}}}} tail").as_bytes()
            );
        }
    }
}

#[cfg(test)]
mod shared_session_tests {
    use super::*;
    #[test]
    fn local_secret_scrub_shared_roots_keep_flags_local_and_end_matching_session() {
        let masks = Arc::new(Sessions::default());
        let first = crate::bash_background::BgTaskRegistry::with_local_secret_masks(
            Arc::new(Mutex::new(None)),
            Arc::clone(&masks),
        );
        let second = crate::bash_background::BgTaskRegistry::with_local_secret_masks(
            Arc::new(Mutex::new(None)),
            masks,
        );
        first.set_local_secret_scrubbing(true);
        second.set_local_secret_scrubbing(true);
        let sink = second
            .local_secret_output_sink("agent", "test-output")
            .unwrap();
        let scope = serde_json::from_value(serde_json::json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "ref":"shared-head", "scope_epoch":1, "kind":"head", "owner_authorized":true
        }))
        .unwrap();
        first
            .register_local_secret_mask(
                "agent",
                &scope,
                "0123456789abcdef0123456789abcdef",
                b"shared-password",
            )
            .unwrap();
        first.set_local_secret_scrubbing(false);
        let mut out = vec![];
        sink.write(&mut out, b"shared-").unwrap();
        sink.write(&mut out, b"password").unwrap();
        sink.finish(&mut out).unwrap();
        assert_eq!(out, b"{{ck-secret:local-0123456789abcdef0123456789abcdef}}");
        first.kill_scope(&scope);
        let sink = second
            .local_secret_output_sink("agent", "test-output")
            .unwrap();
        let mut out = vec![];
        sink.write(&mut out, b"shared-password").unwrap();
        assert!(out.is_empty());
        assert!(sink.state.lock().unwrap().scrubber.is_empty());
        let new_session = second
            .local_secret_output_sink("new-agent", "new-output")
            .unwrap();
        new_session.write(&mut out, b"shared-password").unwrap();
        assert_eq!(out, b"shared-password");
    }
}

#[cfg(test)]
mod pipe_lifetime_tests {
    use super::*;
    #[test]
    fn local_secret_scrub_pipe_lifetime_closes_inherited_writer_and_flushes_tail() {
        use std::io::{Read, Seek, SeekFrom};
        let sessions = Sessions::default();
        let scope = serde_json::from_value(serde_json::json!({
            "owner":{"kind":"reserved","module_id":"prefrontal-core"},
            "ref":"pipe-head", "scope_epoch":1, "kind":"head", "owner_authorized":true
        }))
        .unwrap();
        sessions
            .register(
                "agent",
                &scope,
                "0123456789abcdef0123456789abcdef",
                b"drain-password",
            )
            .unwrap();
        let mut file = tempfile::tempfile().unwrap();
        let (mut writer, inherited_stderr) = sessions
            .pipe_output(
                "agent",
                "held-pipe",
                file.try_clone().unwrap(),
                tempfile::tempfile().unwrap(),
            )
            .unwrap();
        writer.write_all(b"drain-password").unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let grace = crate::bash_background::process::TERMINATE_GRACE;
        let outcome = loop {
            let outcome = sessions.poll_pipe_drain("held-pipe", grace);
            if outcome != PipeDrain::Pending {
                break outcome;
            }
            assert!(std::time::Instant::now() < until);
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert_eq!(outcome, PipeDrain::Expired);
        assert_eq!(
            sessions.poll_pipe_drain("held-pipe", grace),
            PipeDrain::Expired
        );
        sessions.retire_pipe_capture("held-pipe");
        assert!(!sessions.has_pipe_capture("held-pipe"));
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut out = vec![];
        file.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"{{ck-secret:local-0123456789abcdef0123456789abcdef}}");
        drop((writer, inherited_stderr));
    }

    /// A full disk, for example. The command itself may have succeeded.
    #[test]
    fn output_that_could_not_be_saved_is_reported() {
        let sessions = Sessions::default();
        let read_only = tempfile::NamedTempFile::new().unwrap();
        let read_only = std::fs::File::open(read_only.path()).unwrap();
        let (mut writer, stderr) = sessions
            .pipe_output("agent", "unsaved", read_only, tempfile::tempfile().unwrap())
            .unwrap();
        writer.write_all(b"lost output").unwrap();
        drop((writer, stderr));
        let drain = sessions.finish_pipe_drain("unsaved", std::time::Duration::from_secs(30));
        assert_eq!(drain, PipeDrain::Failed);
        assert_eq!(
            drain.gap(),
            Some("Piped output may be incomplete: output capture failed before EOF")
        );
    }
}
