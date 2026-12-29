use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::sync::Mutex;

/// At most this much is in each of three places: read ahead, queued, and in the
/// child's pipe. The monitor moves one chunk per round of about a millisecond,
/// so a small one would slow down `tar c . | sudo tar x`.
pub(super) const CHUNK: usize = 64 * 1024;

pub(super) enum Availability {
    Pending,
    Data,
    Eof,
}

enum SourceKind {
    Regular,
    Socket,
    DeviceNull,
    Stream,
}

pub(in super::super) struct Accounting {
    source: File,
    kind: SourceKind,
    state: Mutex<Ledger>,
}

struct Ledger {
    // This close-on-exec copy is never read. It keeps the kernel's unread
    // byte count available after sudo and the command have closed stdin.
    pipe: Option<io::PipeReader>,
    taken: u64,
    written: u64,
    origin: Option<u64>,
    result: Option<bool>,
}

impl Accounting {
    pub(super) fn new(source: File, pipe: io::PipeReader) -> Self {
        let kind = match source.metadata() {
            Ok(meta) if meta.is_file() => SourceKind::Regular,
            Ok(meta) if meta.file_type().is_socket() => SourceKind::Socket,
            Ok(meta)
                if meta.file_type().is_char_device()
                    && std::fs::metadata("/dev/null")
                        .is_ok_and(|null| meta.rdev() == null.rdev()) =>
            {
                SourceKind::DeviceNull
            }
            _ => SourceKind::Stream,
        };
        Self {
            source,
            kind,
            state: Mutex::new(Ledger {
                pipe: Some(pipe),
                taken: 0,
                written: 0,
                origin: None,
                result: None,
            }),
        }
    }

    pub(super) fn available(&self, timeout_ms: i32) -> io::Result<Availability> {
        let fd = self.source.as_raw_fd();
        match self.kind {
            SourceKind::DeviceNull => return Ok(Availability::Eof),
            SourceKind::Regular if timeout_ms == 0 => {
                let offset = position(fd)?;
                return Ok(if offset < self.source.metadata()?.len() {
                    Availability::Data
                } else {
                    Availability::Eof
                });
            }
            _ => {}
        }
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll is one initialized descriptor record, borrowed for the call.
        match unsafe { libc::poll(&mut poll, 1, timeout_ms) } {
            ..=-1 => return Err(io::Error::last_os_error()),
            0 => return Ok(Availability::Pending),
            _ if poll.revents & libc::POLLNVAL != 0 => {
                return Err(io::ErrorKind::InvalidInput.into())
            }
            _ => {}
        }
        if matches!(self.kind, SourceKind::Socket) && timeout_ms == 0 {
            match recv(fd, &mut [0], libc::MSG_PEEK) {
                Ok(0) => Ok(Availability::Eof),
                Ok(_) => Ok(Availability::Data),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    Ok(Availability::Pending)
                }
                Err(error) => Err(error),
            }
        } else if timeout_ms == 0
            && poll.revents & libc::POLLHUP != 0
            && (poll.revents & libc::POLLIN == 0 || pending_bytes(fd).ok() == Some(0))
        {
            // Darwin can report POLLIN together with POLLHUP for an empty
            // pipe. Inspect its count without consuming bytes or EOF.
            Ok(Availability::Eof)
        } else if poll.revents & libc::POLLIN != 0 || timeout_ms != 0 {
            Ok(Availability::Data)
        } else if poll.revents & libc::POLLHUP != 0 {
            Ok(Availability::Eof)
        } else {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }

    pub(super) fn read(&self, bytes: &mut [u8]) -> io::Result<usize> {
        let fd = self.source.as_raw_fd();
        if matches!(self.kind, SourceKind::Socket) {
            // Socket reads are nonblocking without touching the caller's flags.
            let mut state = self.lock();
            if state.result.is_some() {
                return Ok(0);
            }
            let n = recv(fd, bytes, 0)?;
            state.taken += n as u64;
            return Ok(n);
        }
        let n = if matches!(self.kind, SourceKind::Regular) {
            let offset = {
                let mut state = self.lock();
                if state.result.is_some() {
                    return Ok(0);
                }
                let origin = *state.origin.get_or_insert(position(fd)?);
                origin + state.taken
            };
            self.source.read_at(bytes, offset)?
        } else {
            // Readiness can race another reader of the same stream. A stalled
            // read can hold this thread, but not the monitor or its ledger.
            if self.lock().result.is_some() {
                return Ok(0);
            }
            (&self.source).read(bytes)?
        };
        let mut state = self.lock();
        if state.result.is_some() {
            return Ok(0);
        }
        state.taken += n as u64;
        Ok(n)
    }

    pub(super) fn write(&self, pipe: &mut File, bytes: &[u8]) -> io::Result<usize> {
        let mut state = self.lock();
        let Some(reader) = state.pipe.as_ref() else {
            return Ok(0);
        };
        let queued = pipe_count(reader)?;
        if state.written == 0 && queued != 0 {
            // Do not mix command input with a password still in the pipe.
            return Ok(0);
        }
        let budget = CHUNK.saturating_sub(queued).min(bytes.len());
        let written = pipe.write(&bytes[..budget])?;
        state.written += written as u64;
        Ok(written)
    }

    pub(in super::super) fn finish(&self) -> bool {
        let mut state = self.lock();
        if let Some(result) = state.result {
            return result;
        }
        let pipe = state
            .pipe
            .take()
            .expect("unfinished accounting owns the pipe");
        // Before the sign we have written only a possible password, and have
        // not touched the caller's input. Those bytes are never in the ledger.
        let pending = if state.written == 0 {
            Ok(0)
        } else {
            pipe_count(&pipe)
        };
        drop(pipe);
        let (unread, consumed) = match pending {
            Ok(n) => {
                let consumed = state.written.saturating_sub(n as u64);
                (state.taken.saturating_sub(consumed), Some(consumed))
            }
            Err(_) => (state.taken, None),
        };
        let returned = match (state.origin, consumed) {
            (Some(origin), Some(consumed)) => {
                // Regular-file read-ahead was staged with pread. Commit only
                // the part the child read and don't clobber another reader.
                let fd = self.source.as_raw_fd();
                if consumed == 0 {
                    true
                } else {
                    position(fd).ok() == Some(origin) && seek(fd, origin + consumed).is_ok()
                }
            }
            _ => false,
        };
        let warning = unread != 0 && !returned;
        state.result = Some(warning);
        warning
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn pipe_count(pipe: &io::PipeReader) -> io::Result<usize> {
    pending_bytes(pipe.as_raw_fd())
}

fn pending_bytes(fd: RawFd) -> io::Result<usize> {
    let mut count: libc::c_int = 0;
    // SAFETY: FIONREAD writes an int, never the contents of the pipe.
    if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut count) } == 0 {
        usize::try_from(count).map_err(io::Error::other)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn position(fd: RawFd) -> io::Result<u64> {
    // SAFETY: seek takes an open descriptor and makes no memory accesses.
    let offset = unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) };
    u64::try_from(offset).map_err(|_| io::Error::last_os_error())
}

fn seek(fd: RawFd, offset: u64) -> io::Result<()> {
    let offset = libc::off_t::try_from(offset).map_err(io::Error::other)?;
    // SAFETY: fd is borrowed from the regular input file.
    if unsafe { libc::lseek(fd, offset, libc::SEEK_SET) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn recv(fd: RawFd, bytes: &mut [u8], flags: libc::c_int) -> io::Result<usize> {
    // SAFETY: recv writes at most bytes.len() bytes to the supplied buffer.
    let n = unsafe {
        libc::recv(
            fd,
            bytes.as_mut_ptr().cast(),
            bytes.len(),
            flags | libc::MSG_DONTWAIT,
        )
    };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};
    use std::os::fd::OwnedFd;

    #[test]
    fn sudo_input_peek_does_not_consume_a_pipe_or_confuse_its_eof() {
        let (source, mut writer) = io::pipe().unwrap();
        let mut source = File::from(OwnedFd::from(source));
        let (private, _) = io::pipe().unwrap();
        let input = Accounting::new(source.try_clone().unwrap(), private);
        assert!(matches!(input.available(0).unwrap(), Availability::Pending));
        writer.write_all(b"remaining").unwrap();
        drop(writer);
        assert!(matches!(input.available(0).unwrap(), Availability::Data));
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"remaining");
        assert!(matches!(input.available(0).unwrap(), Availability::Eof));
    }

    #[test]
    fn sudo_input_regular_file_commits_only_bytes_removed_from_the_child_pipe() {
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(b"one\ntwo\nthree\n").unwrap();
        source.rewind().unwrap();
        let (mut child, writer) = io::pipe().unwrap();
        let mut writer = File::from(OwnedFd::from(writer));
        let input = Accounting::new(source.try_clone().unwrap(), child.try_clone().unwrap());
        let mut bytes = [0; CHUNK];
        let read = input.read(&mut bytes).unwrap();
        assert_eq!(
            source.stream_position().unwrap(),
            0,
            "read-ahead stays private"
        );
        assert_eq!(
            input.write(&mut writer, &bytes[..read - 2]).unwrap(),
            read - 2
        );
        let mut first_line = [0; 4];
        child.read_exact(&mut first_line).unwrap();
        assert_eq!(&first_line, b"one\n");
        drop(child);
        drop(writer);
        assert!(!input.finish(), "unread input was returned");
        assert_eq!(source.stream_position().unwrap(), 4);
        let mut remaining = String::new();
        source.read_to_string(&mut remaining).unwrap();
        assert_eq!(remaining, "two\nthree\n");
    }

    #[test]
    fn sudo_input_does_not_move_a_regular_file_used_by_another_reader() {
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(b"0123456789").unwrap();
        source.rewind().unwrap();
        let (mut child, writer) = io::pipe().unwrap();
        let mut writer = File::from(OwnedFd::from(writer));
        let input = Accounting::new(source.try_clone().unwrap(), child.try_clone().unwrap());
        let mut bytes = [0; CHUNK];
        let read = input.read(&mut bytes).unwrap();
        input.write(&mut writer, &bytes[..read]).unwrap();
        child.read_exact(&mut [0; 3]).unwrap();
        source.seek(SeekFrom::Start(8)).unwrap();
        assert!(
            input.finish(),
            "the caller must be told no offset was committed"
        );
        assert_eq!(source.stream_position().unwrap(), 8);
    }

    #[test]
    fn sudo_input_password_residue_is_never_counted() {
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(b"unchanged\n").unwrap();
        source.rewind().unwrap();
        let (reader, mut writer) = io::pipe().unwrap();
        let input = Accounting::new(source.try_clone().unwrap(), reader);
        writer
            .write_all(b"fake-password-that-sudo-did-not-read\n")
            .unwrap();
        assert_ne!(pipe_count(input.lock().pipe.as_ref().unwrap()).unwrap(), 0);
        assert!(!input.finish());
        assert!(input.lock().pipe.is_none());
        assert_eq!(source.stream_position().unwrap(), 0);
    }
}
