//! Relays the command's input without sharing the password-delivery latch.

use super::sign::Sign;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::FileTypeExt;
use std::process::ChildStdin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const INPUT_GRACE: Duration = Duration::from_secs(10);
pub(super) const PROMPT_LIMIT: Duration = Duration::from_secs(30);

struct Chunk {
    bytes: Vec<u8>,
    read_at: Instant,
}

pub(super) struct Input {
    reader: mpsc::Receiver<io::Result<Chunk>>,
    stop: Arc<AtomicBool>,
    sign: Sign,
    chunk: Option<Chunk>,
    offset: usize,
    eof: bool,
    first_byte: Option<Instant>,
}

impl Input {
    pub(super) fn new(source: File, sign: Sign) -> Self {
        // Keep read-ahead bounded to a chunk at each end and one queued.
        // Shared stdin can stall the reader, but not the monitor or stop.
        let (sender, reader) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        std::thread::spawn(move || read_source(source, &cancelled, &sender));
        Self {
            reader,
            stop,
            sign,
            chunk: None,
            offset: 0,
            eof: false,
            first_byte: None,
        }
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

    pub(super) fn sample(&mut self) -> io::Result<()> {
        if self.chunk.is_none() && !self.eof {
            match self.reader.try_recv() {
                Ok(Ok(chunk)) if chunk.bytes.is_empty() => self.eof = true,
                Ok(Ok(chunk)) => {
                    self.first_byte.get_or_insert(chunk.read_at);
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
        pipe: &mut Option<ChildStdin>,
        saw_command: bool,
        no_password_left: bool,
    ) -> io::Result<()> {
        if self.eof && no_password_left {
            drop(pipe.take());
        }
        if let (true, Some(chunk), Some(writer)) = (saw_command, &self.chunk, pipe.as_mut()) {
            nonblocking(writer.as_raw_fd())?;
            match writer.write(&chunk.bytes[self.offset..]) {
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
            if self.offset == chunk.bytes.len() {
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

fn read_source(mut source: File, stop: &AtomicBool, sender: &mpsc::SyncSender<io::Result<Chunk>>) {
    let socket = source
        .metadata()
        .is_ok_and(|meta| meta.file_type().is_socket());
    let fd = source.as_raw_fd();
    while !stop.load(Ordering::Acquire) {
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll points to a single live descriptor record.
        let ready = unsafe { libc::poll(&mut poll, 1, 25) };
        if ready == 0
            || (ready < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted)
        {
            continue;
        }
        if stop.load(Ordering::Acquire) {
            return;
        }
        let mut bytes = vec![0; 4096];
        let read = if ready < 0 {
            Err(io::Error::last_os_error())
        } else if socket {
            // SAFETY: recv can only write within bytes. MSG_DONTWAIT leaves
            // the socket's shared open-file flags alone.
            let n = unsafe {
                libc::recv(
                    fd,
                    bytes.as_mut_ptr().cast(),
                    bytes.len(),
                    libc::MSG_DONTWAIT,
                )
            };
            if n < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(n as usize)
            }
        } else {
            // A sibling can consume the readiness event before this read.
            // Only this reader can be stalled; the start can still end.
            source.read(&mut bytes)
        };
        if stop.load(Ordering::Acquire) {
            return;
        }
        let (item, done) = match read {
            Ok(n) => {
                bytes.truncate(n);
                (
                    Ok(Chunk {
                        bytes,
                        read_at: Instant::now(),
                    }),
                    n == 0,
                )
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
