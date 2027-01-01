//! The bounded inbox between a native watcher backend and its filter thread.
//!
//! A backend must never block on its consumer, so a full inbox drops the
//! event and raises an overflow flag instead. The filter treats the flag as a
//! user-space event drop: it takes the same rescan path as an operating
//! system queue overflow. The inbox also carries a wake signal that does not
//! count as a sender, so a shutdown request can wake an idle filter thread
//! while a backend thread that dies alone still disconnects the inbox.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
#[cfg(any(test, target_os = "macos", windows))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use parking_lot::{Condvar, Mutex};

/// Events the inbox holds before it drops further ones and flags an overflow.
pub const RAW_INBOX_CAPACITY: usize = 16 * super::WATCHER_MAX_BATCH_PATHS;
const IDLE_INBOX_SLOTS: usize = 256;

/// The event info that marks an inbox overflow, in the vocabulary
/// [`super::RescanReason::from_event_info`] already reads.
pub(super) const RAW_INBOX_OVERFLOW_INFO: &str = "rescan: raw inbox full";

type RawEvent = notify::Result<notify::Event>;

/// A backend's end of the inbox. Sending never waits for a slot to open.
///
/// A backend can also feed a plain unbounded channel through
/// `From<mpsc::Sender<_>>`, for example in backend tests.
#[derive(Clone)]
pub struct RawEventSender(SenderKind, Option<fn(&RawEvent) -> bool>);

enum SenderKind {
    Inbox(Arc<InboxState>),
    Channel(mpsc::Sender<RawEvent>),
}

struct InboxState {
    max_events: usize,
    attachment_root: OnceLock<PathBuf>,
    queue: Mutex<Queue>,
    ready: Condvar,
    worker: OnceLock<crate::watcher_backend::workers::Signal>,
    #[cfg(any(test, target_os = "macos", windows))]
    native: OnceLock<NativeStop>,
    #[cfg(any(test, target_os = "macos", windows))]
    stopping: AtomicBool,
}

impl InboxState {
    fn kick_worker(&self) {
        if let Some(worker) = self.worker.get() {
            worker.wake_without_waiting();
        }
    }
}

#[cfg(any(test, target_os = "macos", windows))]
struct NativeStop {
    signal: Box<dyn Fn() + Send + Sync>,
    ended: AtomicBool,
}

/// Kept by the native thread until its platform resources have been released.
#[cfg(any(test, target_os = "macos", windows))]
pub(crate) struct NativeExit(Arc<InboxState>);

#[cfg(any(test, target_os = "macos", windows))]
impl Drop for NativeExit {
    fn drop(&mut self) {
        self.0
            .native
            .get()
            .unwrap()
            .ended
            .store(true, Ordering::Release);
        self.0.kick_worker();
    }
}

struct Queue {
    events: VecDeque<RawEvent>,
    terminal_error: Option<notify::Error>,
    sender_count: usize,
    receiver_alive: bool,
    overflowed: bool,
    wake_pending: bool,
}

impl Queue {
    fn pop_event(&mut self, max_events: usize) -> Option<RawEvent> {
        let Some(event) = self.events.pop_front() else {
            return self.terminal_error.take().map(Err);
        };
        // Retain a small buffer after a burst without reserving any slots at startup.
        if self.events.is_empty() {
            let idle_slots = max_events.min(IDLE_INBOX_SLOTS);
            if self.events.capacity() > idle_slots {
                self.events.shrink_to(idle_slots);
            }
        }
        Some(event)
    }

    fn waiting_for_event(&self) -> bool {
        self.events.is_empty() && self.terminal_error.is_none() && self.sender_count != 0
    }
}

impl Clone for SenderKind {
    fn clone(&self) -> Self {
        match self {
            Self::Inbox(state) => {
                state.queue.lock().sender_count += 1;
                Self::Inbox(Arc::clone(state))
            }
            Self::Channel(sender) => Self::Channel(sender.clone()),
        }
    }
}

impl Drop for SenderKind {
    fn drop(&mut self) {
        if let Self::Inbox(state) = self {
            let mut queue = state.queue.lock();
            queue.sender_count -= 1;
            if queue.sender_count == 0 {
                state.ready.notify_all();
                drop(queue);
                state.kick_worker();
            }
        }
    }
}

impl From<mpsc::Sender<RawEvent>> for RawEventSender {
    fn from(sender: mpsc::Sender<RawEvent>) -> Self {
        Self(SenderKind::Channel(sender), None)
    }
}

impl RawEventSender {
    #[cfg(any(test, target_os = "macos", windows))]
    pub(crate) fn register_native_stop(
        &self,
        signal: impl Fn() + Send + Sync + 'static,
    ) -> Option<NativeExit> {
        let SenderKind::Inbox(state) = &self.0 else {
            return None;
        };
        let stop = state.native.get_or_init(|| NativeStop {
            signal: Box::new(signal),
            ended: AtomicBool::new(false),
        });
        // Pick up a stop requested during attachment. The finishing turn
        // also retries the signal in case shutdown raced this registration.
        if state.stopping.load(Ordering::SeqCst) {
            (stop.signal)();
        }
        Some(NativeExit(Arc::clone(state)))
    }

    /// Report a backend that will not send again, even if ordinary events
    /// have filled the queue. The filter still sees retained events first.
    #[cfg(any(test, target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn send_terminal_error(&self, error: notify::Error) {
        match &self.0 {
            SenderKind::Inbox(state) => {
                let mut queue = state.queue.lock();
                if queue.receiver_alive {
                    queue.terminal_error = Some(error);
                    state.ready.notify_one();
                    drop(queue);
                    state.kick_worker();
                }
            }
            SenderKind::Channel(sender) => {
                let _ = sender.send(Err(error));
            }
        }
    }

    /// Drop unwanted events before they occupy an inbox slot or flag overflow.
    #[must_use]
    pub fn filtered(mut self, accept: fn(&RawEvent) -> bool) -> Self {
        self.1 = Some(accept);
        self
    }

    /// Reuse the project attachment's resolved root for filter diagnostics.
    /// It belongs to this inbox, not to the process-wide root counters.
    #[cfg(any(test, target_os = "linux", target_os = "macos", windows))]
    pub(crate) fn set_attachment_root(&self, root: &Path) {
        if let SenderKind::Inbox(state) = &self.0 {
            let _ = state.attachment_root.set(root.to_path_buf());
        }
    }

    /// Queues `event`, or drops it and flags an overflow when the inbox is
    /// full. Fails only once the receiver is gone, like `mpsc::Sender::send`.
    ///
    /// # Errors
    ///
    /// The receiver was dropped; the event is handed back.
    pub fn send(&self, event: RawEvent) -> Result<(), mpsc::SendError<RawEvent>> {
        if self.1.is_some_and(|accept| !accept(&event)) {
            return Ok(());
        }
        let state = match &self.0 {
            SenderKind::Inbox(state) => state,
            SenderKind::Channel(sender) => return sender.send(event),
        };
        let mut queue = state.queue.lock();
        if !queue.receiver_alive {
            return Err(mpsc::SendError(event));
        }
        if queue.events.len() == state.max_events {
            queue.overflowed = true;
        } else {
            queue.events.push_back(event);
            state.ready.notify_one();
        }
        drop(queue);
        state.kick_worker();
        Ok(())
    }
}

/// The filter thread's end of the inbox.
pub struct RawEventReceiver {
    state: Arc<InboxState>,
}

#[cfg(test)]
#[test]
fn terminal_error_follows_retained_events_even_when_the_raw_inbox_is_full() {
    let (sender, receiver) = raw_event_channel_with_capacity(1);
    sender
        .send(Ok(notify::Event::new(notify::EventKind::Other)))
        .unwrap();
    sender.send_terminal_error(notify::Error::generic("inotify reader stopped"));
    assert!(matches!(receiver.try_recv(), Ok(Ok(_))));
    assert!(
        matches!(receiver.try_recv(), Ok(Err(error)) if error.to_string() == "inotify reader stopped")
    );
}

impl Drop for RawEventReceiver {
    fn drop(&mut self) {
        self.close();
    }
}

/// Wakes a filter thread waiting on its inbox. Holding one does not keep the
/// inbox connected.
#[derive(Clone)]
pub struct RawInboxWaker(Arc<InboxState>);

impl RawInboxWaker {
    pub(super) fn try_slot_bytes(&self) -> Option<u64> {
        let slots = self.0.queue.try_lock()?.events.capacity();
        Some(
            crate::memory::usize_to_u64(slots)
                .saturating_mul(std::mem::size_of::<RawEvent>() as u64),
        )
    }

    pub fn wake(&self) {
        let mut queue = self.0.queue.lock();
        if queue.receiver_alive && !queue.wake_pending {
            queue.wake_pending = true;
            self.0.ready.notify_all();
            drop(queue);
            self.0.kick_worker();
        }
    }

    pub(crate) fn connect(&self, worker: crate::watcher_backend::workers::Signal) {
        let _ = self.0.worker.set(worker);
    }

    pub(super) fn request_shared_shutdown(&self) {
        #[cfg(any(test, target_os = "macos", windows))]
        self.request_native_stop();
        self.0.kick_worker();
    }

    #[cfg(any(test, target_os = "macos", windows))]
    pub(super) fn request_native_stop(&self) {
        self.0.stopping.store(true, Ordering::SeqCst);
        if let Some(native) = self.0.native.get() {
            (native.signal)();
        }
    }

    #[cfg(any(test, target_os = "macos", windows))]
    pub(super) fn native_is_running(&self) -> bool {
        self.0
            .native
            .get()
            .is_some_and(|native| !native.ended.load(Ordering::Acquire))
    }
}

/// An inbox of [`RAW_INBOX_CAPACITY`] events.
#[must_use]
pub fn raw_event_channel() -> (RawEventSender, RawEventReceiver) {
    raw_event_channel_with_capacity(RAW_INBOX_CAPACITY)
}

#[must_use]
/// A bounded inbox with a caller-specific capacity in events.
pub fn raw_event_channel_with_capacity(capacity: usize) -> (RawEventSender, RawEventReceiver) {
    let state = Arc::new(InboxState {
        max_events: capacity,
        attachment_root: OnceLock::new(),
        queue: Mutex::new(Queue {
            events: VecDeque::new(),
            terminal_error: None,
            sender_count: 1,
            receiver_alive: true,
            overflowed: false,
            wake_pending: false,
        }),
        ready: Condvar::new(),
        worker: OnceLock::new(),
        #[cfg(any(test, target_os = "macos", windows))]
        native: OnceLock::new(),
        #[cfg(any(test, target_os = "macos", windows))]
        stopping: AtomicBool::new(false),
    });
    (
        RawEventSender(SenderKind::Inbox(Arc::clone(&state)), None),
        RawEventReceiver { state },
    )
}

impl RawEventReceiver {
    pub(super) fn close(&self) {
        let retained = {
            let mut queue = self.state.queue.lock();
            queue.receiver_alive = false;
            (
                std::mem::take(&mut queue.events),
                queue.terminal_error.take(),
            )
        };
        drop(retained);
    }

    pub(super) fn attachment_root(&self) -> Option<&Path> {
        self.state.attachment_root.get().map(PathBuf::as_path)
    }

    pub(super) fn has_untaken_loss(&self) -> bool {
        let queue = self.state.queue.lock();
        queue.overflowed || queue.terminal_error.is_some()
    }

    #[must_use]
    pub fn waker(&self) -> RawInboxWaker {
        RawInboxWaker(Arc::clone(&self.state))
    }

    /// Whether an event was dropped since the last call, clearing the flag.
    pub fn take_overflow(&self) -> bool {
        std::mem::take(&mut self.state.queue.lock().overflowed)
    }

    /// The next event, waiting up to `timeout`. A wake ends the wait early
    /// and reports `Timeout`, so the caller re-checks its own state.
    ///
    /// # Errors
    ///
    /// `Timeout` after `timeout` or a wake; `Disconnected` once every
    /// sender is gone and the inbox is empty.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<RawEvent, mpsc::RecvTimeoutError> {
        let mut queue = self.state.queue.lock();
        self.state.ready.wait_while_for(
            &mut queue,
            |q| !q.wake_pending && q.waiting_for_event(),
            timeout,
        );
        self.poll_queue(&mut queue, false)
            .unwrap_or(Err(mpsc::RecvTimeoutError::Timeout))
    }

    pub(super) fn recv_timeout_for_filter(
        &self,
        timeout: Duration,
    ) -> Result<RawEvent, mpsc::RecvTimeoutError> {
        let mut queue = self.state.queue.lock();
        self.state.ready.wait_while_for(
            &mut queue,
            |q| !q.overflowed && !q.wake_pending && q.waiting_for_event(),
            timeout,
        );
        self.poll_queue(&mut queue, true)
            .unwrap_or(Err(mpsc::RecvTimeoutError::Timeout))
    }

    pub(super) fn poll(&self) -> Option<Result<RawEvent, mpsc::RecvTimeoutError>> {
        self.poll_queue(&mut self.state.queue.lock(), true)
    }

    fn poll_queue(
        &self,
        queue: &mut Queue,
        include_loss: bool,
    ) -> Option<Result<RawEvent, mpsc::RecvTimeoutError>> {
        // A producer can fill the inbox between two consumer operations.
        // Inspect loss and remove the next event under the same lock.
        if include_loss && std::mem::take(&mut queue.overflowed) {
            return Some(Ok(Ok(notify::Event::new(notify::EventKind::Other)
                .set_flag(notify::event::Flag::Rescan)
                .set_info(RAW_INBOX_OVERFLOW_INFO))));
        }
        // Prefer the wake when both are ready, leaving queued events for later receives.
        if std::mem::take(&mut queue.wake_pending) {
            return Some(Err(mpsc::RecvTimeoutError::Timeout));
        }
        match queue.pop_event(self.state.max_events) {
            Some(event) => Some(Ok(event)),
            None if queue.sender_count == 0 => Some(Err(mpsc::RecvTimeoutError::Disconnected)),
            None => None,
        }
    }

    /// The next event, waiting for one; wakes are ignored.
    ///
    /// # Errors
    ///
    /// Every sender is gone and the inbox is empty.
    pub fn recv(&self) -> Result<RawEvent, mpsc::RecvError> {
        let mut queue = self.state.queue.lock();
        self.state
            .ready
            .wait_while(&mut queue, |q| q.waiting_for_event());
        queue
            .pop_event(self.state.max_events)
            .ok_or(mpsc::RecvError)
    }

    /// The next queued event, if any.
    ///
    /// # Errors
    ///
    /// `Empty` with nothing queued; `Disconnected` once every sender is gone
    /// and the inbox is empty.
    pub fn try_recv(&self) -> Result<RawEvent, mpsc::TryRecvError> {
        let mut queue = self.state.queue.lock();
        match queue.pop_event(self.state.max_events) {
            Some(event) => Ok(event),
            None if queue.sender_count == 0 => Err(mpsc::TryRecvError::Disconnected),
            None => Err(mpsc::TryRecvError::Empty),
        }
    }

    /// Events queued now, for tests and measurements.
    #[must_use]
    pub fn len(&self) -> usize {
        self.state.queue.lock().events.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.state.queue.lock().events.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repeated_native_stop_request_reissues_the_signal() {
        let (tx, rx) = raw_event_channel();
        let (signal, requested) = mpsc::channel();
        let _exit = tx.register_native_stop(move || signal.send(()).unwrap());
        rx.waker().request_native_stop();
        rx.waker().request_native_stop();
        assert_eq!(requested.try_iter().count(), 2);
    }

    #[test]
    fn empty_inbox_has_no_retained_storage() {
        let (_tx, rx) = raw_event_channel();
        assert_eq!(rx.state.queue.lock().events.capacity(), 0);
    }

    #[test]
    fn full_inbox_drops_events_and_releases_burst_storage_afterward() {
        let (tx, rx) = raw_event_channel();
        let other_producer = tx.clone();
        std::thread::scope(|scope| {
            let produce = |sender: RawEventSender| {
                for _ in 0..RAW_INBOX_CAPACITY {
                    sender
                        .send(Ok(notify::Event::new(notify::EventKind::Any)))
                        .unwrap();
                }
            };
            scope.spawn(move || produce(other_producer));
            produce(tx.clone());
        });
        assert_eq!(rx.len(), RAW_INBOX_CAPACITY);
        assert!(rx.take_overflow());
        assert!(!rx.take_overflow());
        tx.send(Ok(notify::Event::new(notify::EventKind::Other)))
            .unwrap();
        assert!(rx.take_overflow(), "a later drop must raise the flag again");
        for _ in 0..RAW_INBOX_CAPACITY {
            assert_eq!(rx.try_recv().unwrap().unwrap().kind, notify::EventKind::Any);
        }
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        assert_eq!(rx.state.queue.lock().events.capacity(), IDLE_INBOX_SLOTS);
    }

    #[test]
    fn wake_is_coalesced_and_does_not_consume_events() {
        let (tx, rx) = raw_event_channel();
        let waker = rx.waker();
        waker.wake();
        waker.wake();
        tx.send(Ok(notify::Event::new(notify::EventKind::Any)))
            .unwrap();
        tx.send(Ok(notify::Event::new(notify::EventKind::Other)))
            .unwrap();
        assert_eq!(rx.recv().unwrap().unwrap().kind, notify::EventKind::Any);
        let first = rx.recv_timeout(Duration::ZERO);
        let second = rx.recv_timeout(Duration::ZERO);
        let event = match (first, second) {
            (Ok(event), Err(mpsc::RecvTimeoutError::Timeout))
            | (Err(mpsc::RecvTimeoutError::Timeout), Ok(event)) => event,
            other => panic!("expected one wake and one event, got {other:?}"),
        };
        assert_eq!(event.unwrap().kind, notify::EventKind::Other);
        assert!(!rx.state.queue.lock().wake_pending);
    }

    #[test]
    fn a_wake_ends_an_idle_timed_receive() {
        let (_tx, rx) = raw_event_channel();
        let waker = rx.waker();
        let (out, result) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                out.send(rx.recv_timeout(Duration::from_secs(10))).unwrap();
            });
            waker.wake();
            assert!(matches!(
                result.recv_timeout(Duration::from_secs(5)).unwrap(),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
        });
    }

    #[test]
    fn last_sender_disconnects_after_drain_even_with_a_waker() {
        let (tx, rx) = raw_event_channel();
        let waker = rx.waker();
        let last_sender = tx.clone();
        tx.send(Ok(notify::Event::new(notify::EventKind::Other)))
            .unwrap();
        drop(tx);
        assert_eq!(rx.recv().unwrap().unwrap().kind, notify::EventKind::Other);
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| rx.recv_timeout(Duration::from_secs(30)));
            drop(last_sender);
            assert!(matches!(
                waiting.join().unwrap(),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ));
        });
        assert!(rx.recv().is_err());
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        drop(waker);
    }

    #[test]
    fn dropping_the_receiver_releases_queued_events_and_rejects_sends() {
        let (tx, rx) = raw_event_channel();
        let waker = rx.waker();
        tx.send(Ok(notify::Event::new(notify::EventKind::Any)))
            .unwrap();
        drop(rx);
        let returned = tx
            .send(Ok(notify::Event::new(notify::EventKind::Other)))
            .unwrap_err();
        assert_eq!(returned.0.unwrap().kind, notify::EventKind::Other);
        assert_eq!(waker.0.queue.lock().events.capacity(), 0);
    }
}
