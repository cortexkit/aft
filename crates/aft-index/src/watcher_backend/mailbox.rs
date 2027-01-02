use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender, TrySendError};

#[cfg(target_os = "macos")]
type Events = Vec<notify::Result<notify::Event>>;
#[cfg(target_os = "linux")]
type Events = notify::Result<notify::Event>;

#[cfg(target_os = "linux")]
pub(super) const NATIVE_QUEUE_CAPACITY: usize = crate::watcher_filter::RAW_INBOX_CAPACITY;
#[cfg(target_os = "macos")]
pub(super) const NATIVE_BATCH_EVENT_LIMIT: usize = 1024;
#[cfg(target_os = "macos")]
const NATIVE_QUEUE_CAPACITY: usize = 4;

pub(super) enum Message {
    Events(Events),
    Loss,
    Wake,
    #[cfg(target_os = "linux")]
    Failed(notify::Error),
}

#[derive(Debug)]
pub(super) struct Wake {
    channel: Sender<()>,
    #[cfg(target_os = "linux")]
    worker: std::sync::OnceLock<super::workers::Signal>,
}

impl Wake {
    pub(super) fn signal(&self) -> bool {
        // A pending wake already sends the backend around to check its controls.
        let alive = !matches!(
            self.channel.try_send(()),
            Err(TrySendError::Disconnected(()))
        );
        #[cfg(target_os = "linux")]
        self.kick_worker();
        alive
    }

    #[cfg(target_os = "linux")]
    pub(super) fn connect(&self, worker: super::workers::Signal) {
        let _ = self.worker.set(worker);
    }

    #[cfg(target_os = "linux")]
    fn kick_worker(&self) {
        if let Some(worker) = self.worker.get() {
            worker.wake();
        }
    }
}

#[derive(Clone)]
pub(super) struct NativeSender {
    data: Sender<Events>,
    loss: Arc<AtomicBool>,
    wake: Arc<Wake>,
    #[cfg(target_os = "linux")]
    failure: Sender<notify::Error>,
}

impl NativeSender {
    #[cfg(target_os = "linux")]
    pub(super) fn fail(&self, error: notify::Error) {
        // A dead reader cannot send any more events. Its terminal notice
        // must not be dropped even when the ordinary mailbox is full.
        let _ = self.failure.try_send(error);
        self.wake.signal();
    }

    /// False means the queue dropped these events and recorded the loss instead.
    pub(super) fn send(&self, events: Events) -> Result<bool, ()> {
        // Each mailbox has one reader thread or callback that sends, so nothing
        // else can fill the last place between this check and the send.
        if self.data.len() >= NATIVE_QUEUE_CAPACITY {
            if !self.loss.swap(true, Ordering::AcqRel) {
                self.wake.signal();
            }
            return Ok(false);
        }
        self.data.send(events).map_err(|_| ())?;
        #[cfg(target_os = "linux")]
        self.wake.kick_worker();
        Ok(true)
    }
}

pub(super) struct Mailbox {
    data: Receiver<Events>,
    loss: Arc<AtomicBool>,
    wake: Receiver<()>,
    #[cfg(target_os = "linux")]
    failure: Receiver<notify::Error>,
}

pub(super) fn channel() -> (NativeSender, Mailbox, Arc<Wake>) {
    // `send` keeps the limit. A bounded channel would allocate all its places at
    // once, which is 1 MiB per watched project on Linux, nearly always empty.
    let (data, input) = crossbeam_channel::unbounded();
    let (signal, wake) = crossbeam_channel::bounded(1);
    let signal = Arc::new(Wake {
        channel: signal,
        #[cfg(target_os = "linux")]
        worker: std::sync::OnceLock::new(),
    });
    let loss = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    let (failure_tx, failure) = crossbeam_channel::bounded(1);
    let tx = NativeSender {
        data,
        loss: loss.clone(),
        wake: signal.clone(),
        #[cfg(target_os = "linux")]
        failure: failure_tx,
    };
    (
        tx,
        Mailbox {
            data: input,
            loss,
            wake,
            #[cfg(target_os = "linux")]
            failure,
        },
        signal,
    )
}

impl Mailbox {
    pub(super) fn receive(
        &self,
        deadline: Option<Instant>,
    ) -> Result<Message, mpsc::RecvTimeoutError> {
        if self.loss.swap(false, Ordering::AcqRel) {
            return Ok(Message::Loss);
        }
        self.receive_retained(deadline)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn retained_len(&self) -> usize {
        self.data.len()
    }

    // The receiver can finish a bounded prefix without a later loss jumping
    // ahead of it. Control wakes still take priority over the prefix's data.
    pub(super) fn receive_retained(
        &self,
        deadline: Option<Instant>,
    ) -> Result<Message, mpsc::RecvTimeoutError> {
        #[cfg(target_os = "linux")]
        if let Ok(error) = self.failure.try_recv() {
            return Ok(Message::Failed(error));
        }
        let timer = deadline.map_or_else(crossbeam_channel::never, crossbeam_channel::at);
        crossbeam_channel::select_biased! {
            recv(self.wake) -> wake => wake.map(|()| Message::Wake).map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            recv(self.data) -> data => data.map(Message::Events).map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            recv(timer) -> _ => Err(mpsc::RecvTimeoutError::Timeout),
        }
    }
}

pub(super) fn loss_event() -> notify::Event {
    notify::Event::new(notify::EventKind::Other)
        .set_flag(notify::event::Flag::Rescan)
        .set_info("rescan: native mailbox full")
}

#[cfg(target_os = "macos")]
pub(super) fn next_deadline(first: Option<Instant>, second: Option<Instant>) -> Option<Instant> {
    first.into_iter().chain(second).min()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn terminal_reader_error_has_room_in_a_full_mailbox() {
        let (sender, receiver, _) = channel();
        for _ in 0..NATIVE_QUEUE_CAPACITY {
            assert!(sender
                .send(Ok(notify::Event::new(notify::EventKind::Other)))
                .unwrap());
        }
        sender.fail(notify::Error::generic("reader stopped"));
        assert!(
            matches!(receiver.receive(Some(Instant::now())), Ok(Message::Failed(error)) if error.to_string() == "reader stopped")
        );
    }

    #[test]
    fn index_store_regression_native_queue_bounds_callback_backlog() {
        let (sender, receiver, wake) = channel();
        let event = || {
            let event = Ok(notify::Event::new(notify::EventKind::Other));
            #[cfg(target_os = "macos")]
            let event = vec![event];
            event
        };
        for _ in 0..NATIVE_QUEUE_CAPACITY {
            assert!(sender.send(event()).unwrap());
        }
        assert!(wake.signal());
        for _ in 0..2 {
            assert!(!sender.send(event()).unwrap());
        }
        let receive = || receiver.receive(Some(Instant::now()));
        assert!(matches!(receive(), Ok(Message::Loss)));
        let event = loss_event();
        assert!(event.need_rescan());
        assert_eq!(
            crate::watcher_filter::RescanReason::from_event_info(event.info()).as_str(),
            "native_mailbox_full"
        );
        assert!(matches!(receive(), Ok(Message::Wake)));
        for _ in 0..NATIVE_QUEUE_CAPACITY {
            assert!(matches!(receive(), Ok(Message::Events(_))));
        }
        assert!(matches!(receive(), Err(mpsc::RecvTimeoutError::Timeout)));
    }
}
