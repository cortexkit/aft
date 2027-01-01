use std::io::{self, BufReader, Read};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crate::cache::Cached;

use super::{child, ended, platform, wire, DocumentError};

#[cfg(all(feature = "test-support", not(test)))]
pub(super) static TEST_EXECUTABLE: std::sync::OnceLock<std::path::PathBuf> =
    std::sync::OnceLock::new();

struct Transfer {
    request: wire::Request,
    bytes: Vec<u8>,
    operation: Operation,
}

enum Operation {
    Read(mpsc::Sender<io::Result<wire::Answer>>),
    Edit(wire::EditText, mpsc::Sender<io::Result<wire::EditAnswer>>),
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    Scan(mpsc::Sender<io::Result<super::scan::pixels::Picture>>),
}

impl Operation {
    fn edit_text(&self) -> Option<&wire::EditText> {
        match self {
            Self::Read(_) => None,
            Self::Edit(text, _) => Some(text),
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Self::Scan(_) => None,
        }
    }
}

pub(super) struct Reader {
    child: Child,
    tx: Option<mpsc::Sender<Transfer>>,
    io_thread: Option<JoinHandle<()>>,
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
}

impl Reader {
    pub(super) fn start(deadline: Instant) -> io::Result<Self> {
        #[cfg(all(feature = "test-support", not(test)))]
        let executable = TEST_EXECUTABLE.get().cloned();
        #[cfg(any(not(feature = "test-support"), test))]
        let executable = None;
        let mut command =
            Command::new(executable.map_or_else(aft_base::pinned_executable::path, Ok)?);
        command
            .env_clear()
            // pdf_oxide caps each decoded stream, not the sum of its internal
            // reads. The child memory and time limits also cover those reads.
            .env("PDF_OXIDE_MAX_DECOMPRESS_MB", "64")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let parent = std::process::id().to_string();
        #[cfg(not(test))]
        command.arg(child::ENTRY_ARG).arg(parent);
        #[cfg(test)]
        super::tests::configure_fixture(&mut command, parent);
        platform::configure(&mut command);

        let child = aft_base::process_spawn::with_spawn_lock(|held| held.spawn(&mut command))?;
        let mut reader = Self {
            child,
            tx: None,
            io_thread: None,
            #[cfg(windows)]
            job: None,
        };
        #[cfg(windows)]
        {
            reader.job = Some(platform::attach_job(&reader.child)?);
        }
        let input = reader
            .child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing reader stdin"))?;
        let output = reader
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing reader stdout"))?;
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        reader.io_thread = Some(thread::Builder::new().name("document-pipes".into()).spawn(
            move || {
                transfer_frames(input, output, rx, ready_tx);
            },
        )?);
        reader.tx = Some(tx);
        let ready = ready_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(io::Error::other)
            .and_then(|ready| ready);
        if let Err(error) = ready {
            // It closes its pipes by exiting, so its status follows at once.
            thread::sleep(std::time::Duration::from_millis(20));
            return Err(match reader.child.try_wait() {
                Ok(Some(status)) if status.code() == Some(child::NOT_CONFINED.into()) => {
                    io::Error::other("document reader could not give up its access")
                }
                _ => error,
            });
        }
        Ok(reader)
    }

    pub(super) fn ended(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    pub(super) fn read(
        &mut self,
        request: wire::Request,
        bytes: Vec<u8>,
        deadline: Instant,
    ) -> Cached {
        let format = request.format;
        let (tx, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(Transfer {
                request,
                bytes,
                operation: Operation::Read(tx),
            })
            .map_err(|_| ended("document reader closed its pipes"))?;
        let answer = self.wait(rx, deadline)?;
        if answer.as_ref().is_ok_and(|text| text.format != format) {
            return Err(ended("document reader sent a response for another format"));
        }
        answer.map(std::sync::Arc::new)
    }

    pub(super) fn edit(
        &mut self,
        request: wire::Request,
        bytes: Vec<u8>,
        edit: wire::EditText,
        deadline: Instant,
    ) -> Result<wire::EditAnswer, DocumentError> {
        let format = request.format;
        let (tx, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(Transfer {
                request,
                bytes,
                operation: Operation::Edit(edit, tx),
            })
            .map_err(|_| ended("document reader closed its pipes"))?;
        let answer = self.wait(rx, deadline)?;
        if answer
            .as_ref()
            .is_ok_and(|edited| edited.text.format != format)
        {
            return Err(ended("document reader sent a response for another format"));
        }
        Ok(answer)
    }

    fn wait<T>(
        &self,
        rx: mpsc::Receiver<io::Result<T>>,
        deadline: Instant,
    ) -> Result<T, DocumentError> {
        self.wait_while(rx, deadline, cfg!(target_os = "macos"), || true)?
            .ok_or_else(|| ended("document reader work was cancelled"))
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) fn scan(
        &mut self,
        request: wire::Request,
        bytes: Vec<u8>,
        deadline: Instant,
        keep_running: impl Fn() -> bool,
    ) -> Result<Option<super::scan::pixels::Picture>, DocumentError> {
        let (tx, rx) = mpsc::channel();
        self.tx
            .as_ref()
            .unwrap()
            .send(Transfer {
                request,
                bytes,
                operation: Operation::Scan(tx),
            })
            .map_err(|_| ended("document reader closed its pipes"))?;
        self.wait_while(rx, deadline, true, keep_running)
    }

    fn wait_while<T>(
        &self,
        rx: mpsc::Receiver<io::Result<T>>,
        deadline: Instant,
        poll: bool,
        keep_running: impl Fn() -> bool,
    ) -> Result<Option<T>, DocumentError> {
        loop {
            if !keep_running() {
                return Ok(None);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ended("document reader exceeded its time limit"));
            }
            let remaining = if poll {
                remaining.min(std::time::Duration::from_millis(20))
            } else {
                remaining
            };
            let result = rx.recv_timeout(remaining);
            #[cfg(target_os = "macos")]
            if !matches!(
                &result,
                Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected)
            ) && !platform::memory_within_limit(&self.child)
            {
                return Err(ended(
                    "document reader footprint exceeded its limit or could not be measured",
                ));
            }
            match result {
                Ok(Ok(answer)) if Instant::now() <= deadline => return Ok(Some(answer)),
                Ok(Ok(_)) => return Err(ended("document reader exceeded its time limit")),
                Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ended("document reader ended or returned an invalid answer"));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.tx = None;
        // A parser may never return to read EOF, and a pipe write may be
        // blocked until the child closes its endpoints. Reap before joining.
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(thread) = self.io_thread.take() {
            let _ = thread.join();
        }
    }
}

fn transfer_frames(
    mut input: ChildStdin,
    output: ChildStdout,
    rx: mpsc::Receiver<Transfer>,
    ready: mpsc::Sender<io::Result<()>>,
) {
    let mut output = BufReader::new(output);
    let startup = (|| {
        #[cfg(test)]
        super::tests::skip_test_harness(&mut output)?;
        let mut hello = [0; child::READY.len()];
        output.read_exact(&mut hello)?;
        if hello != child::READY {
            return Err(io::Error::other("invalid document reader handshake"));
        }
        Ok(())
    })();
    let started = startup.is_ok();
    if ready.send(startup).is_err() || !started {
        return;
    }
    for transfer in rx {
        let written = wire::write_request(
            &mut input,
            transfer.request,
            &transfer.bytes,
            transfer.operation.edit_text(),
        );
        let still_open = match transfer.operation {
            Operation::Read(tx) => {
                send_answer(tx, written.and_then(|()| wire::read_answer(&mut output)))
            }
            Operation::Edit(_, tx) => send_answer(
                tx,
                written.and_then(|()| wire::read_edit_answer(&mut output)),
            ),
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Operation::Scan(tx) => send_answer(
                tx,
                written.and_then(|()| super::scan::pixels::Picture::read(&mut output)),
            ),
        };
        if !still_open {
            break;
        }
    }
}

fn send_answer<T>(tx: mpsc::Sender<io::Result<T>>, result: io::Result<T>) -> bool {
    let open = result.is_ok();
    let _ = tx.send(result);
    open
}
