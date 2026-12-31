use std::io::{self, BufReader, Read};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crate::cache::Cached;

use super::{child, ended, platform, wire, DocumentError};

struct Transfer {
    request: wire::Request,
    bytes: Vec<u8>,
    answer: mpsc::Sender<io::Result<wire::Answer>>,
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
        let mut command = Command::new(aft_base::pinned_executable::path()?);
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
        ready_rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(io::Error::other)??;
        Ok(reader)
    }

    pub(super) fn ended(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn pid(&self) -> u32 {
        self.child.id()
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
                answer: tx,
            })
            .map_err(|_| ended("document reader closed its pipes"))?;
        let answer = self.wait(rx, deadline)?;
        if answer.as_ref().is_ok_and(|text| text.format != format) {
            return Err(ended("document reader sent a response for another format"));
        }
        answer.map(std::sync::Arc::new)
    }

    fn wait(
        &self,
        rx: mpsc::Receiver<io::Result<wire::Answer>>,
        deadline: Instant,
    ) -> Result<wire::Answer, DocumentError> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(ended("document reader exceeded its time limit"));
            }
            #[cfg(target_os = "macos")]
            let remaining = remaining.min(std::time::Duration::from_millis(20));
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
                Ok(Ok(answer)) if Instant::now() <= deadline => return Ok(answer),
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
        let answer = wire::write_request(&mut input, &transfer.request, &transfer.bytes)
            .and_then(|()| wire::read_answer(&mut output));
        let still_open = answer.is_ok();
        let _ = transfer.answer.send(answer);
        if !still_open {
            break;
        }
    }
}
