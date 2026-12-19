use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Weak};
use std::time::{Duration, Instant};

use super::{spawn_status_emit, StatusEmitterState};

pub(super) const STATUS_DEBOUNCE_MS: u64 = 1_000;

/// The sender into the one debounce thread that serves every context's status
/// emitter. A thread per context would sit blocked for as long as the context
/// lives, and the daemon keeps a context for every root it has served, idle
/// or not.
pub(super) fn status_debounce_sender() -> mpsc::Sender<Weak<StatusEmitterState>> {
    static SENDER: std::sync::LazyLock<mpsc::Sender<Weak<StatusEmitterState>>> =
        std::sync::LazyLock::new(|| {
            let (notify, rx) = mpsc::channel();
            std::thread::Builder::new()
                .name("aft-status-debounce".to_string())
                .spawn(move || status_debounce_loop(rx))
                .expect("spawn status debounce thread");
            notify
        });
    SENDER.clone()
}

pub(super) fn status_debounce_loop(rx: mpsc::Receiver<Weak<StatusEmitterState>>) {
    status_debounce_loop_with_clock(
        rx,
        #[cfg(test)]
        |_| Instant::now(),
    );
}

/// Coalesce status signals per emitter: the first signal opens a window of
/// `STATUS_DEBOUNCE_MS`, later signals inside it only replace the pending
/// snapshot, and the window's close pushes the latest one. Windows of
/// different emitters run independently. Returns once every sender is gone.
///
/// This thread only keeps time. Building a push can read the project's
/// filesystem, which may sit on a slow or unavailable mount, so each push is
/// built and sent on a thread of its own: one stalled project then delays
/// only its own status. An emitter whose previous push is still running gets
/// its window re-armed, so its latest snapshot follows once that push ends
/// and it never has more than one push thread.
pub(super) fn status_debounce_loop_with_clock(
    rx: mpsc::Receiver<Weak<StatusEmitterState>>,
    #[cfg(test)] mut expiry_clock: impl FnMut(Option<Instant>) -> Instant,
) {
    // Every window has the same length, so arrival order is deadline order.
    let mut windows: VecDeque<(Instant, Weak<StatusEmitterState>)> = VecDeque::new();
    loop {
        #[cfg(not(test))]
        let now = Instant::now();
        #[cfg(test)]
        let now = expiry_clock(windows.front().map(|(deadline, _)| *deadline));
        while windows
            .front()
            .is_some_and(|(deadline, _)| *deadline <= now)
        {
            let Some((_, state)) = windows.pop_front() else {
                break;
            };
            // A context dropped inside its window pushes nothing.
            let Some(strong) = state.upgrade() else {
                continue;
            };
            if strong.emitting.swap(true, Ordering::AcqRel) {
                windows.push_back((now + Duration::from_millis(STATUS_DEBOUNCE_MS), state));
                continue;
            }
            spawn_status_emit(strong);
        }
        let signalled = match windows.front() {
            Some((deadline, _)) => {
                match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(state) => state,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
            None => match rx.recv() {
                Ok(state) => state,
                Err(_) => return,
            },
        };
        if !windows
            .iter()
            .any(|(_, open)| Weak::ptr_eq(open, &signalled))
        {
            windows.push_back((
                Instant::now() + Duration::from_millis(STATUS_DEBOUNCE_MS),
                signalled,
            ));
        }
    }
}
