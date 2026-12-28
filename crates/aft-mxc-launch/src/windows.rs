use crate::startup_retry::{self, Attempt, Output};
use crate::task_child_failure;
use mxc_sdk::v1::{self, dev, MxcProcess, SpawnStdio, WaitResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

mod memory;
mod ssh_starter;
mod task_child;

const PROTOCOL: u32 = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    protocol: u32,
    request: Value,
    #[serde(default)]
    capture_pipes: bool,
    bash_start_marker: Option<String>,
    memory_mib: Option<u64>,
    cancel: PathBuf,
    exit: PathBuf,
    failure: PathBuf,
    task_child_report: Option<PathBuf>,
}

pub(super) fn main() -> i32 {
    if let Some(code) = ssh_starter::run_if_starter() {
        return code;
    }
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(|arg| arg.to_str())
    {
        Some("--support") => support(),
        Some("--task-child") => task_child::main(),
        Some("--launch") => {
            let Ok(launch) = serde_json::from_reader::<_, Launch>(io::stdin().lock()) else {
                return 78;
            };
            match launch.run() {
                Ok(code) => code,
                Err(error) => {
                    let _ = std::fs::write(&launch.failure, b"sandbox_unavailable");
                    // AFT writes this line to its log. No command has run, so
                    // nothing of one can stand here.
                    eprintln!("sandbox_unavailable: {error}");
                    let _ = std::fs::write(&launch.exit, b"78");
                    78
                }
            }
        }
        _ => 2,
    }
}

fn support() -> i32 {
    // MXC reports the native advertised feature rather than inferring it from
    // the OS build number. The same API can support backported host builds.
    let supported = v1::probe(None).is_ok_and(|probe| {
        probe.tier == Some("base-container") && probe.probes.base_container_supports_deny_paths
    });
    println!(
        "{}",
        json!({"protocol": PROTOCOL, "processContainerDenyPaths": supported})
    );
    0
}

impl Launch {
    fn run(&self) -> Result<i32, Box<dyn std::error::Error>> {
        if self.protocol != PROTOCOL || self.request["containment"] != "processcontainer" {
            return Err(io::Error::other("invalid MXC launcher request").into());
        }
        if self
            .bash_start_marker
            .as_ref()
            .is_some_and(|marker| marker.is_empty() || !self.capture_pipes)
        {
            return Err(io::Error::other("invalid MXC Bash start marker").into());
        }
        let _memory = self.memory_mib.map(memory::join).transpose()?;
        // Keep the file opened before the container starts; the command may
        // replace the path, so do not reopen it.
        let report = self
            .task_child_report
            .as_ref()
            .map(|path| {
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)?;
                std::fs::File::open(path)
            })
            .transpose()?;
        let request = serde_json::to_string(&self.request)?;
        let code = startup_retry::once(
            self.bash_start_marker.is_some(),
            || self.attempt(&request),
            || !matches!(self.cancel.try_exists(), Ok(false)),
            || {
                task_child::debug(
                    "MXC Git Bash exited with 0xC0000005 before starting; retrying once",
                )
            },
        )?;
        if let Some(record) = task_child_failure::reported_failure(code, report) {
            let marker = [b"sandbox_unavailable".as_slice(), &record].concat();
            std::fs::write(&self.failure, marker)?;
        }
        std::fs::write(&self.exit, code.to_string())?;
        Ok(code)
    }

    fn attempt(&self, request: &str) -> Result<Attempt, Box<dyn std::error::Error>> {
        let mut options = dev::SpawnExtendedJsonOptions::default();
        options.stdio = if self.capture_pipes {
            SpawnStdio::Pipes
        } else {
            SpawnStdio::Inherit
        };
        let mut process = dev::spawn_with_extended_options_json(request, options)?;
        let output = self
            .capture_pipes
            .then(|| capture_output(&mut process, self.bash_start_marker.clone()));
        let outcome = loop {
            if let Some(outcome) = process.try_wait_detailed()? {
                let _ = process.wait_detailed()?;
                break outcome;
            }
            if self.cancel.try_exists()? {
                process.kill()?;
                break process.wait_detailed()?;
            }
            thread::sleep(Duration::from_millis(50));
        };
        let code = match outcome {
            WaitResult::Exited(code) => code,
            WaitResult::TimedOut => 124,
        };
        let output = if let Some((stdout, stderr)) = output {
            let stdout = stdout.join();
            let stderr = stderr.join();
            Some((
                stdout.map_err(|_| io::Error::other("MXC stdout forwarding stopped"))??,
                stderr.map_err(|_| io::Error::other("MXC stderr forwarding stopped"))??,
            ))
        } else {
            None
        };
        Ok(Attempt { code, output })
    }
}

type Forwarding = thread::JoinHandle<io::Result<Output>>;

fn capture_output(process: &mut MxcProcess, marker: Option<String>) -> (Forwarding, Forwarding) {
    // Nothing from the caller is ever sent down this pipe, including on retry.
    drop(process.take_stdin());
    let stdout = process.take_stdout();
    let stderr = process.take_stderr();
    (
        thread::spawn(move || startup_retry::copy_output(stdout, io::stdout(), marker.as_deref())),
        thread::spawn(move || startup_retry::copy_output(stderr, io::stderr(), None)),
    )
}
