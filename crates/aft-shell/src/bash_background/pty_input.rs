//! Input to a PTY task's terminal.
//!
//! A pseudoterminal holds only a few KiB of input its program has not read.
//! A blocking write of more waits until the program reads, which may be never:
//! the program may be busy, waiting on something else, or gone while another
//! process still holds the terminal. A writer blocked that way also kept the
//! writer lock, so the reader could not answer a cursor-position query, which
//! stopped it draining output and could stall the program for good.
//!
//! So on Unix the PTY master is non-blocking. Agent input waits for room
//! without holding the writer lock, up to a deadline, and stops early once the
//! task stops. The writer lock is held only for single non-blocking writes. A
//! cursor-position reply that does not fit is queued and written as soon as
//! the terminal has room, ahead of the agent input still to be sent.
//!
//! Windows ConPTY input (and a Unix master that could not be made
//! non-blocking) can only be written with blocking writes. There an agent
//! write runs on a helper thread that the caller waits on up to the same
//! deadline, so the call always returns. The helper holds the write turn
//! until it ends, so a write that timed out still blocks later writes instead
//! of piling up threads. The output reader never waits for the writer lock
//! the helper holds: a cursor-position reply it cannot send is queued, and
//! the helper sends it ahead of its next piece of input, or when it ends.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long one agent write waits for the program to read its input.
pub const INPUT_DEADLINE: Duration = Duration::from_secs(5);

/// Longest single wait for room in the terminal (or for a helper thread's
/// write), so a task that stops during a write is noticed promptly.
const ROOM_WAIT_SLICE: Duration = Duration::from_millis(50);

/// How long the output reader waits before retrying a cursor-position reply
/// whose writer lock is briefly held by someone other than an agent write.
const REPLY_RETRY_SLICE: Duration = Duration::from_millis(10);

/// The size of each blocking write a helper thread makes. Between pieces it
/// sends any owed cursor-position replies and stops once its caller has given
/// up, so after a timeout at most one piece still in flight can reach the
/// program later.
const BLOCKING_PIECE: usize = 256;

/// The answer to a cursor-position query (DSR, `ESC[6n`). AFT owns both ends
/// of the terminal and reports a conservative position of row 1, column 1.
const CURSOR_POSITION_REPLY: &[u8] = b"\x1b[1;1R";

pub(crate) type PtyWriter = Arc<Mutex<Box<dyn Write + Send>>>;

/// Why `bash_write` could not send its whole input to a task's terminal.
#[derive(Debug, PartialEq, Eq)]
pub enum PtyWriteError {
    TaskNotFound,
    TaskNotPty,
    /// The task was not running, or stopped during the write.
    TaskExited,
    /// The program did not read its input within [`INPUT_DEADLINE`].
    InputTimeout {
        written: usize,
        pending: usize,
    },
    Failed(String),
}

impl PtyWriteError {
    /// The error code a caller expecting `write_pty`'s plain errors sees.
    pub(crate) fn into_code(self) -> String {
        match self {
            Self::TaskNotFound => "task_not_found".to_string(),
            Self::TaskNotPty => "task_not_pty".to_string(),
            Self::TaskExited => "task_exited".to_string(),
            Self::InputTimeout { .. } => "input_timeout".to_string(),
            Self::Failed(message) => message,
        }
    }
}

/// Why an agent write stopped before all of its input was written.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WriteStop {
    /// The task stopped running.
    Stopped,
    /// The program did not read its input before the deadline; `written`
    /// bytes were sent.
    TimedOut {
        written: usize,
    },
    Failed(String),
}

pub(crate) struct PtyInput {
    writer: PtyWriter,
    /// The PTY master, set non-blocking, for waiting until it is readable or
    /// writable. `None` keeps blocking writes (Windows, or a master that could
    /// not be made non-blocking).
    #[cfg(unix)]
    master: Option<std::os::fd::OwnedFd>,
    replies: Arc<Replies>,
    turns: Arc<Turns>,
}

/// Cursor-position replies owed to the program.
struct Replies {
    owed: AtomicUsize,
    /// Bytes of the first owed reply already written. Changed only while the
    /// writer lock is held.
    written: AtomicUsize,
}

/// Whether an agent write is in progress: whole writes take turns, so two
/// writes never interleave their bytes.
struct Turns {
    writing: Mutex<bool>,
    turn_free: Condvar,
}

/// What a blocking write's helper thread shares with the caller waiting on it.
struct HelperProgress {
    /// Input bytes whose write has returned.
    written: AtomicUsize,
    /// Set when the caller has stopped waiting; the helper then sends no more
    /// input.
    abandoned: AtomicBool,
}

impl PtyInput {
    /// Input written with blocking writes, each agent write on a helper
    /// thread so that its caller can stop waiting at the deadline.
    pub(crate) fn blocking(writer: Box<dyn Write + Send>) -> Self {
        Self {
            writer: Arc::new(Mutex::new(writer)),
            #[cfg(unix)]
            master: None,
            replies: Arc::new(Replies {
                owed: AtomicUsize::new(0),
                written: AtomicUsize::new(0),
            }),
            turns: Arc::new(Turns {
                writing: Mutex::new(false),
                turn_free: Condvar::new(),
            }),
        }
    }

    /// Input for the PTY whose master is `master_fd`. The master's file
    /// description is shared with `writer` and the output reader, so making it
    /// non-blocking here makes all of them non-blocking.
    #[cfg(unix)]
    pub(crate) fn for_master(
        writer: Box<dyn Write + Send>,
        master_fd: Option<std::os::fd::RawFd>,
    ) -> Self {
        let mut input = Self::blocking(writer);
        input.master = master_fd.and_then(|fd| match non_blocking_duplicate(fd) {
            Ok(master) => Some(master),
            Err(error) => {
                crate::slog_warn!("PTY input stays blocking: {error}");
                None
            }
        });
        input
    }

    pub(crate) fn writer(&self) -> &PtyWriter {
        &self.writer
    }

    /// Whether reads and writes on this terminal can return `WouldBlock`.
    pub(crate) fn non_blocking(&self) -> bool {
        #[cfg(unix)]
        {
            self.master.is_some()
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// Answer a cursor-position query the reader saw. Never waits for an
    /// agent write: a reply that cannot be written now is queued, and the
    /// agent write sends it ahead of its remaining input.
    pub(crate) fn reply_cursor_position(&self) {
        self.replies.owed.fetch_add(1, Ordering::SeqCst);
        self.try_send_replies();
        if self.non_blocking() {
            return;
        }
        // With blocking writes nothing else polls for a chance to send, so
        // wait out a brief holder of the writer lock, such as the launch
        // writing its start-up input to the terminal. An agent write's helper
        // sends owed replies itself, so never wait for one.
        while self.replies.owed.load(Ordering::SeqCst) > 0 && !self.turns.taken() {
            std::thread::sleep(REPLY_RETRY_SLICE);
            self.try_send_replies();
        }
    }

    /// Write owed replies if the writer is free and the terminal has room.
    pub(crate) fn try_send_replies(&self) {
        if self.replies.owed.load(Ordering::SeqCst) == 0 {
            return;
        }
        if let Ok(mut writer) = self.writer.try_lock() {
            if self.replies.send(&mut writer).is_err() {
                // The program's input is closed or broken, so no reply can
                // reach it. Drop what is owed: the output reader must keep
                // draining output to the end instead of waiting to send.
                self.replies.abandon();
            }
        }
    }

    /// Wait until the terminal has output to read (or has hung up). While
    /// replies are owed, also wakes when there is room to send them and sends
    /// what fits.
    pub(crate) fn wait_for_output(&self) {
        #[cfg(unix)]
        if let Some(master) = &self.master {
            let owed = self.replies.owed.load(Ordering::SeqCst) > 0;
            let events = if owed {
                libc::POLLIN | libc::POLLOUT
            } else {
                libc::POLLIN
            };
            poll(master, events, owed.then_some(ROOM_WAIT_SLICE));
            self.try_send_replies();
        }
    }

    /// Write all of `input` as one agent write: after any earlier agent write
    /// and before any later one. Waits for room at most until `deadline` and
    /// stops once `stopped` reports the task no longer runs.
    pub(crate) fn write(
        &self,
        input: &[u8],
        deadline: Instant,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(), WriteStop> {
        let turn = self.turns.take(deadline, stopped)?;
        #[cfg(unix)]
        if let Some(master) = &self.master {
            let _turn = turn;
            return self.write_non_blocking(master, input, deadline, stopped);
        }
        self.write_on_helper(turn, input, deadline, stopped)
    }

    /// Write `input` with blocking writes on a helper thread, waiting for it
    /// at most until `deadline`. The helper keeps the write turn until it
    /// ends. When the caller stops waiting it reports the bytes written so
    /// far, and the helper sends no more input after the piece in flight.
    fn write_on_helper(
        &self,
        turn: TurnGuard,
        input: &[u8],
        deadline: Instant,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(), WriteStop> {
        let progress = Arc::new(HelperProgress {
            written: AtomicUsize::new(0),
            abandoned: AtomicBool::new(false),
        });
        let (done_tx, done_rx) = mpsc::channel();
        let writer = Arc::clone(&self.writer);
        let replies = Arc::clone(&self.replies);
        let shared = Arc::clone(&progress);
        let input = input.to_vec();
        // The helper is detached: a write the program never reads must not
        // hold this call past its deadline.
        let _helper = std::thread::Builder::new()
            .name("aft-pty-input".into())
            .spawn(move || {
                let _turn = turn;
                let result = write_pieces(&writer, &replies, &input, &shared);
                // A reply queued while this thread held the writer lock is
                // sent now; the reader did not wait for it.
                if replies.owed.load(Ordering::SeqCst) > 0 {
                    if let Ok(mut writer) = writer.lock() {
                        let _ = replies.send(&mut writer);
                    }
                }
                let _ = done_tx.send(result);
            })
            .map_err(|error| WriteStop::Failed(format!("failed to write to PTY: {error}")))?;
        loop {
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(ROOM_WAIT_SLICE);
            match done_rx.recv_timeout(wait) {
                Ok(result) => return result.map(|_| ()),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(poisoned()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            let task_stopped = stopped();
            if !task_stopped && Instant::now() < deadline {
                continue;
            }
            progress.abandoned.store(true, Ordering::SeqCst);
            // The helper may have finished all of the input just as the wait
            // ended.
            if let Ok(result @ (Ok(true) | Err(_))) = done_rx.try_recv() {
                return result.map(|_| ());
            }
            return Err(if task_stopped {
                WriteStop::Stopped
            } else {
                WriteStop::TimedOut {
                    written: progress.written.load(Ordering::SeqCst),
                }
            });
        }
    }

    #[cfg(unix)]
    fn write_non_blocking(
        &self,
        master: &std::os::fd::OwnedFd,
        input: &[u8],
        deadline: Instant,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(), WriteStop> {
        let mut written = 0;
        loop {
            if stopped() {
                return Err(WriteStop::Stopped);
            }
            {
                let mut writer = self.writer.lock().map_err(|_| poisoned())?;
                let failed = |error: io::Error| {
                    WriteStop::Failed(format!("failed to write to PTY: {error}"))
                };
                // Replies the program is waiting for go ahead of input it has
                // not been sent yet, as a terminal would answer them.
                if self.replies.send(&mut writer).map_err(failed)? {
                    while written < input.len() {
                        match writer.write(&input[written..]) {
                            Ok(0) => break,
                            Ok(n) => written += n,
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                            Err(error) => return Err(failed(error)),
                        }
                    }
                }
                if written == input.len() {
                    return writer.flush().map_err(|error| {
                        WriteStop::Failed(format!("failed to flush PTY writer: {error}"))
                    });
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(WriteStop::TimedOut { written });
            }
            poll(
                master,
                libc::POLLOUT,
                Some((deadline - now).min(ROOM_WAIT_SLICE)),
            );
        }
    }
}

impl Replies {
    /// Write owed replies, in order. Returns whether all were written; the
    /// caller holds the writer lock.
    fn send(&self, writer: &mut Box<dyn Write + Send>) -> io::Result<bool> {
        while self.owed.load(Ordering::SeqCst) > 0 {
            let sent = self.written.load(Ordering::SeqCst);
            match writer.write(&CURSOR_POSITION_REPLY[sent..]) {
                Ok(0) => return Ok(false),
                Ok(n) if sent + n == CURSOR_POSITION_REPLY.len() => {
                    self.written.store(0, Ordering::SeqCst);
                    self.owed.fetch_sub(1, Ordering::SeqCst);
                }
                Ok(n) => self.written.store(sent + n, Ordering::SeqCst),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(true)
    }

    /// Forget every owed reply, including a partly written one.
    fn abandon(&self) {
        self.owed.store(0, Ordering::SeqCst);
        self.written.store(0, Ordering::SeqCst);
    }
}

/// A helper thread's blocking write of `input`, a piece at a time. Before
/// each piece it sends the replies the program is waiting for, as a terminal
/// would answer them, and it stops sending input once its caller has given
/// up waiting. Returns whether all of `input` was written.
fn write_pieces(
    writer: &PtyWriter,
    replies: &Replies,
    input: &[u8],
    progress: &HelperProgress,
) -> Result<bool, WriteStop> {
    let failed = |error: io::Error| WriteStop::Failed(format!("failed to write to PTY: {error}"));
    let mut writer = writer.lock().map_err(|_| poisoned())?;
    for piece in input.chunks(BLOCKING_PIECE) {
        replies.send(&mut writer).map_err(failed)?;
        if progress.abandoned.load(Ordering::SeqCst) {
            return Ok(false);
        }
        writer.write_all(piece).map_err(failed)?;
        progress.written.fetch_add(piece.len(), Ordering::SeqCst);
    }
    replies.send(&mut writer).map_err(failed)?;
    writer
        .flush()
        .map(|()| true)
        .map_err(|error| WriteStop::Failed(format!("failed to flush PTY writer: {error}")))
}

impl Turns {
    /// Wait for earlier agent writes to finish, then hold the turn until the
    /// returned guard is dropped.
    fn take(
        self: &Arc<Self>,
        deadline: Instant,
        stopped: &dyn Fn() -> bool,
    ) -> Result<TurnGuard, WriteStop> {
        let mut writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        while *writing {
            if stopped() {
                return Err(WriteStop::Stopped);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(WriteStop::TimedOut { written: 0 });
            }
            writing = self
                .turn_free
                .wait_timeout(writing, (deadline - now).min(Duration::from_millis(50)))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        *writing = true;
        Ok(TurnGuard(Arc::clone(self)))
    }

    /// Whether an agent write holds the turn.
    fn taken(&self) -> bool {
        *self.writing.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct TurnGuard(Arc<Turns>);

impl Drop for TurnGuard {
    fn drop(&mut self) {
        *self
            .0
            .writing
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = false;
        self.0.turn_free.notify_one();
    }
}

fn poisoned() -> WriteStop {
    WriteStop::Failed("PTY writer lock poisoned".to_string())
}

/// A non-blocking duplicate of `fd`. The flag is on the file description that
/// every duplicate of the master shares.
#[cfg(unix)]
fn non_blocking_duplicate(fd: std::os::fd::RawFd) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, BorrowedFd};
    // SAFETY: the caller's master stays open for this call.
    let duplicate = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
    let raw = duplicate.as_raw_fd();
    // SAFETY: `raw` is open and owned by `duplicate`.
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(duplicate)
}

/// Wait until `fd` reports one of `events` (or hangs up), at most `timeout`
/// when given.
#[cfg(unix)]
fn poll(fd: &std::os::fd::OwnedFd, events: libc::c_short, timeout: Option<Duration>) {
    use std::os::fd::AsRawFd;
    let mut request = libc::pollfd {
        fd: fd.as_raw_fd(),
        events,
        revents: 0,
    };
    // Round up so a wait under a millisecond does not become a busy loop.
    let timeout_ms = timeout.map_or(-1, |timeout| {
        timeout
            .as_micros()
            .div_ceil(1000)
            .clamp(1, i32::MAX as u128) as libc::c_int
    });
    // SAFETY: `request` is one valid pollfd for the duration of the call.
    unsafe {
        libc::poll(&mut request, 1, timeout_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, RecvTimeoutError};

    /// A program behind a blocking terminal: writes to it block until it
    /// starts reading, like ConPTY input whose pipe is full.
    #[derive(Clone, Default)]
    struct Program {
        reading: Arc<(Mutex<bool>, Condvar)>,
        received: Arc<Mutex<Vec<u8>>>,
    }

    impl Program {
        fn input(&self) -> Arc<PtyInput> {
            Arc::new(PtyInput::blocking(Box::new(self.clone())))
        }

        fn start_reading(&self) {
            *self.reading.0.lock().unwrap() = true;
            self.reading.1.notify_all();
        }

        fn received(&self) -> Vec<u8> {
            self.received.lock().unwrap().clone()
        }

        fn wait_for(&self, done: impl Fn(&[u8]) -> bool) -> Vec<u8> {
            let give_up = Instant::now() + Duration::from_secs(15);
            loop {
                let received = self.received();
                if done(&received) || Instant::now() > give_up {
                    return received;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    impl Write for Program {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let (lock, started) = &*self.reading;
            let mut reading = lock.lock().unwrap();
            while !*reading {
                reading = started.wait(reading).unwrap();
            }
            drop(reading);
            self.received.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn reply_position(received: &[u8]) -> Option<usize> {
        received
            .windows(CURSOR_POSITION_REPLY.len())
            .position(|window| window == CURSOR_POSITION_REPLY)
    }

    /// Wait until an agent write holds the writer lock (it is blocked in the
    /// program's terminal).
    fn wait_until_writing(input: &PtyInput) {
        let give_up = Instant::now() + Duration::from_secs(15);
        while input.writer().try_lock().is_ok() {
            assert!(Instant::now() < give_up, "the write never started");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Run `run` on its own thread and wait at most `limit` for it.
    fn within<T: Send + 'static>(
        limit: Duration,
        run: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, RecvTimeoutError> {
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(run());
        });
        finished.recv_timeout(limit)
    }

    #[test]
    fn blocking_write_returns_at_its_deadline_without_holding_up_replies() {
        let program = Program::default();
        let input = program.input();
        let writing = Arc::clone(&input);
        let result = within(Duration::from_secs(5), move || {
            writing.write(
                &[b'x'; 4096],
                Instant::now() + Duration::from_millis(200),
                &|| false,
            )
        })
        .expect("a write the program never reads must return at its deadline");
        let Err(WriteStop::TimedOut { written }) = result else {
            panic!("expected a timeout, got {result:?}");
        };
        assert!(written < 4096, "{written}");

        let replying = Arc::clone(&input);
        within(Duration::from_secs(5), move || {
            replying.reply_cursor_position()
        })
        .expect("the output reader must not wait for a stuck agent write");

        // The timed-out write still holds the turn, so a later write waits
        // for it instead of adding a second stuck writer.
        let later = input.write(
            b"later",
            Instant::now() + Duration::from_millis(100),
            &|| false,
        );
        assert_eq!(later, Err(WriteStop::TimedOut { written: 0 }));

        program.start_reading();
        let received = program.wait_for(|received| reply_position(received).is_some());
        assert!(
            reply_position(&received).is_some(),
            "the queued reply was never sent"
        );
        let sent_input = received.iter().filter(|&&byte| byte == b'x').count();
        assert!(
            sent_input < 4096,
            "input the caller reported unsent was sent anyway ({sent_input} bytes)"
        );

        let after = input.write(b"after", Instant::now() + Duration::from_secs(30), &|| {
            false
        });
        assert_eq!(after, Ok(()));
        assert!(program.received().ends_with(b"after"));
    }

    #[test]
    fn blocking_write_sends_a_queued_reply_ahead_of_its_remaining_input() {
        let program = Program::default();
        let input = program.input();
        let writing = Arc::clone(&input);
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(writing.write(
                &[b'x'; 4096],
                Instant::now() + Duration::from_secs(30),
                &|| false,
            ));
        });
        // Let the write reach the terminal and block there.
        wait_until_writing(&input);
        let replying = Arc::clone(&input);
        within(Duration::from_secs(5), move || {
            replying.reply_cursor_position()
        })
        .expect("the output reader must not wait for a blocked agent write");
        program.start_reading();
        assert_eq!(finished.recv_timeout(Duration::from_secs(30)), Ok(Ok(())));
        let received = program.received();
        assert_eq!(received.len(), 4096 + CURSOR_POSITION_REPLY.len());
        let position = reply_position(&received).expect("reply sent");
        assert!(
            position < 4096,
            "the reply must go ahead of input not yet sent, found at {position}"
        );
    }

    /// A program that closed its input: every write fails for good.
    struct ClosedInput;

    impl Write for ClosedInput {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_reply_to_a_program_whose_input_closed_does_not_hold_up_the_reader() {
        let input = Arc::new(PtyInput::blocking(Box::new(ClosedInput)));
        let replying = Arc::clone(&input);
        within(Duration::from_secs(5), move || {
            replying.reply_cursor_position()
        })
        .expect("the output reader must not retry a write that can never succeed");
        assert_eq!(input.replies.owed.load(Ordering::SeqCst), 0);
    }
}
