//! Relays the command's input without sharing the password-delivery latch.

use super::sign::Sign;
mod accounting;
pub(super) use accounting::Accounting;
use accounting::{Availability, CHUNK};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const INPUT_GRACE: Duration = Duration::from_secs(10);
pub(super) const PROMPT_LIMIT: Duration = Duration::from_secs(30);

pub(super) struct Input {
    accounting: Arc<Accounting>,
    reader: Option<mpsc::Receiver<io::Result<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    sign: Sign,
    chunk: Option<Vec<u8>>,
    offset: usize,
    eof: bool,
    first_byte: Option<Instant>,
}

impl Input {
    pub(super) fn new(source: File, sign: Sign, pipe: io::PipeReader) -> Self {
        Self {
            accounting: Arc::new(Accounting::new(source, pipe)),
            reader: None,
            stop: Arc::new(AtomicBool::new(false)),
            sign,
            chunk: None,
            offset: 0,
            eof: false,
            first_byte: None,
        }
    }

    pub(super) fn accounting(&self) -> Arc<Accounting> {
        self.accounting.clone()
    }

    pub(super) fn saw_command(&mut self) -> bool {
        self.sign.check()
    }

    pub(super) fn waiting(&self) -> bool {
        self.first_byte.is_some()
    }

    pub(super) fn timed_out(&self, started: Instant, password_written: Option<Instant>) -> bool {
        self.first_byte.is_some_and(|first_byte| {
            Instant::now() >= input_deadline(started, password_written, first_byte)
        })
    }

    pub(super) fn sample(&mut self, seen: bool) -> io::Result<()> {
        if self.eof {
            return Ok(());
        }
        if !seen {
            match self.accounting.available(0) {
                Ok(Availability::Pending) => {}
                Ok(Availability::Data) => {
                    self.first_byte.get_or_insert_with(Instant::now);
                }
                Ok(Availability::Eof) => self.eof = true,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
            return Ok(());
        }
        let reader = self.reader.get_or_insert_with(|| {
            // Read only after the sign. Keep a chunk at each end and one
            // queued; the reader may stall without holding up the monitor.
            let (sender, reader) = mpsc::sync_channel(1);
            let source = self.accounting.clone();
            let cancelled = self.stop.clone();
            std::thread::spawn(move || read_source(&source, &cancelled, &sender));
            reader
        });
        if self.chunk.is_none() {
            match reader.try_recv() {
                Ok(Ok(chunk)) if chunk.is_empty() => self.eof = true,
                Ok(Ok(chunk)) => {
                    self.chunk = Some(chunk);
                    self.offset = 0;
                }
                Ok(Err(err)) => return Err(err),
                Err(mpsc::TryRecvError::Disconnected) => {
                    return Err(io::ErrorKind::BrokenPipe.into())
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        Ok(())
    }

    /// Once the sign is seen, the monitor is done writing passwords. It can
    /// make its own end of the pipe nonblocking without touching the caller's.
    pub(super) fn relay(
        &mut self,
        pipe: &mut Option<File>,
        saw_command: bool,
        no_password_left: bool,
    ) -> io::Result<()> {
        if self.eof && no_password_left {
            drop(pipe.take());
        }
        if let (true, Some(chunk), Some(writer)) = (saw_command, &self.chunk, pipe.as_mut()) {
            nonblocking(writer.as_raw_fd())?;
            match self.accounting.write(writer, &chunk[self.offset..]) {
                Ok(n) => self.offset += n,
                Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {
                    // The command can close stdin without failing its start.
                    drop(pipe.take());
                    self.stop.store(true, Ordering::Release);
                    self.eof = true;
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(err) => return Err(err),
            }
            if self.offset == chunk.len() {
                self.chunk = None;
            }
        }
        Ok(())
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn input_deadline(
    started: Instant,
    password_written: Option<Instant>,
    first_byte: Instant,
) -> Instant {
    let deadline = password_written.map_or(started + PROMPT_LIMIT, |at| at + INPUT_GRACE);
    deadline.max(first_byte + INPUT_GRACE)
}

fn read_source(
    source: &Accounting,
    stop: &AtomicBool,
    sender: &mpsc::SyncSender<io::Result<Vec<u8>>>,
) {
    while !stop.load(Ordering::Acquire) {
        let ready = source.available(25);
        if stop.load(Ordering::Acquire) {
            return;
        }
        let mut bytes = vec![0; CHUNK];
        let read = match ready {
            Ok(Availability::Pending) => continue,
            Ok(Availability::Eof) => Ok(0),
            Ok(Availability::Data) => source.read(&mut bytes),
            Err(error) => Err(error),
        };
        if stop.load(Ordering::Acquire) {
            return;
        }
        let (item, done) = match read {
            Ok(n) => {
                bytes.truncate(n);
                (Ok(bytes), n == 0)
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(err) => (Err(err), true),
        };
        if sender.send(item).is_err() || done {
            return;
        }
    }
}

fn nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fd is borrowed from the private write end of sudo's pipe.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0
        || (flags & libc::O_NONBLOCK == 0
            && unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0)
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sudo_input_deadline_requires_a_byte_and_respects_both_clocks() {
        let start = Instant::now();
        let seconds = |n| start + Duration::from_secs(n);
        assert_eq!(
            input_deadline(start, Some(seconds(3)), seconds(1)),
            seconds(13)
        );
        assert_eq!(
            input_deadline(start, Some(seconds(3)), seconds(18)),
            seconds(28)
        );
        assert_eq!(input_deadline(start, None, seconds(1)), seconds(30));
        assert_eq!(input_deadline(start, None, seconds(28)), seconds(38));
    }
}
