use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aft_base::private_storage::{self, PrivateTempDir};

use super::{
    invalid, media_len, platform, Header, Mode, Pixels, Raster, Reply, ENTRY_ARG,
    PICTURE_FILE_BYTES, READY,
};

pub(super) fn decode(
    bytes: Vec<u8>,
    mode: Mode,
    idle: bool,
    deadline: Instant,
    keep_running: impl Fn() -> bool,
) -> io::Result<Option<Reply>> {
    if bytes.is_empty() || bytes.len() as u64 > PICTURE_FILE_BYTES {
        return Ok(None);
    }
    let executable = aft_base::pinned_executable::path()?;
    let (mut command, _proof, _listener) = sandbox_command(&executable)?;
    command
        .arg(ENTRY_ARG)
        .arg(std::process::id().to_string())
        .arg(if idle { "idle" } else { "open" });
    run(command, bytes, mode, deadline, keep_running, false)
}

pub(super) fn sandbox_command(
    executable: &Path,
) -> io::Result<(Command, PrivateTempDir, TcpListener)> {
    let home = private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-heic-proof-")?;
    let directory = home.path().canonicalize()?;
    let proof = directory.join("proof");
    private_storage::options()
        .write(true)
        .create_new(true)
        .open(&proof)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let executable = executable.canonicalize()?;
    let executable_dir = executable.parent().ok_or_else(invalid)?;
    let caller_home = aft_base::read_deny::home_folder();
    if !caller_home.is_absolute() {
        return Err(invalid());
    }
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command.arg("-p").arg(include_str!("decoder.sb"));
    for (name, value) in [
        ("AFT_EXECUTABLE", executable.as_path()),
        ("AFT_EXECUTABLE_DIR", executable_dir),
        (
            "AFT_APP_FOLDER",
            crate::process::scan::macos::app_folder(&executable),
        ),
        ("AFT_HOME_PARENT", directory.as_path()),
        ("AFT_CALLER_HOME", caller_home.as_path()),
    ] {
        let mut parameter = OsString::from(format!("{name}="));
        parameter.push(value.as_os_str());
        command.arg("-D").arg(parameter);
    }
    command
        .arg(executable)
        .current_dir("/")
        .env_clear()
        .env("HOME", &directory)
        .env("CFFIXED_USER_HOME", &directory)
        .env("AFT_SCAN_PROOF", proof)
        .env("AFT_SCAN_PROOF_ADDR", listener.local_addr()?.to_string());
    Ok((command, home, listener))
}

struct Process {
    child: Child,
    pipe: Option<JoinHandle<()>>,
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(pipe) = self.pipe.take() {
            let _ = pipe.join();
        }
    }
}

pub(super) fn run(
    mut command: Command,
    bytes: Vec<u8>,
    mode: Mode,
    deadline: Instant,
    keep_running: impl Fn() -> bool,
    test_harness: bool,
) -> io::Result<Option<Reply>> {
    if !keep_running() || Instant::now() >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let child = aft_base::process_spawn::with_spawn_lock(|held| held.spawn(&mut command))?;
    let mut process = Process { child, pipe: None };
    let mut input = process.child.stdin.take().ok_or_else(invalid)?;
    let mut output = io::BufReader::new(process.child.stdout.take().ok_or_else(invalid)?);
    let (send, receive) = mpsc::sync_channel(1);
    process.pipe = Some(
        thread::Builder::new()
            .name("heic-decoder-pipes".into())
            .spawn(move || {
                let answer = (|| {
                    #[cfg(test)]
                    if test_harness {
                        super::super::super::tests::skip_test_harness(&mut output)?;
                    }
                    #[cfg(not(test))]
                    let _ = test_harness;
                    let mut hello = [0; 4];
                    output.read_exact(&mut hello)?;
                    if hello != READY {
                        return Err(invalid());
                    }
                    input.write_all(&[mode.byte()])?;
                    input.write_all(&(bytes.len() as u32).to_le_bytes())?;
                    input.write_all(&bytes)?;
                    input.flush()?;
                    drop(bytes);
                    read_reply(output, mode)
                })();
                let _ = send.send(answer);
            })?,
    );
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || !keep_running() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match receive.recv_timeout(left.min(Duration::from_millis(20))) {
            Ok(answer) => return answer,
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(invalid()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if !platform::memory_within_limit(&process.child) {
                    return Err(io::Error::other(
                        "HEIC decoder exceeded its memory limit or exited",
                    ));
                }
            }
        }
    }
}

pub(super) fn read_reply(mut output: impl Read, mode: Mode) -> io::Result<Option<Reply>> {
    let mut tag = [0];
    output.read_exact(&mut tag)?;
    match tag[0] {
        0 => return Ok(None),
        1 => {}
        _ => return Err(invalid()),
    }
    let mut fields = [0; 9];
    output.read_exact(&mut fields)?;
    let header = Header {
        orientation: fields[0],
        width: u32::from_le_bytes(fields[1..5].try_into().unwrap()),
        height: u32::from_le_bytes(fields[5..9].try_into().unwrap()),
    };
    if !header.valid() {
        return Err(invalid());
    }
    let (width, height) = header.upright(header.target(mode));
    let pixels = match mode {
        Mode::Header => Pixels::Header,
        Mode::Scan => {
            let count = Raster::pixel_count(width, height).ok_or_else(invalid)?;
            let mut gray = vec![0; count];
            output.read_exact(&mut gray)?;
            Pixels::Scan(Raster {
                width,
                height,
                gray,
            })
        }
        Mode::Media => {
            // The request and header determine the exact payload size. Never
            // allocate based on a length sent by the decoder.
            let count = media_len(width, height).ok_or_else(invalid)?;
            let mut rgb = vec![0; count];
            output.read_exact(&mut rgb)?;
            Pixels::Media(rgb)
        }
    };
    Ok(Some(Reply { header, pixels }))
}
