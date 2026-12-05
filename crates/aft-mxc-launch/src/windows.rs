use mxc_sdk::v1::{self, dev, SpawnStdio, WaitResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

mod memory;

const PROTOCOL: u32 = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    protocol: u32,
    request: Value,
    memory_mib: Option<u64>,
    cancel: PathBuf,
    exit: PathBuf,
    failure: PathBuf,
}

pub(super) fn main() -> i32 {
    match std::env::args_os()
        .nth(1)
        .as_deref()
        .and_then(|arg| arg.to_str())
    {
        Some("--support") => support(),
        Some("--launch") => {
            let Ok(launch) = serde_json::from_reader::<_, Launch>(io::stdin().lock()) else {
                return 78;
            };
            match launch.run() {
                Ok(code) => code,
                Err(error) => {
                    // This is a private diagnostic for host debugging. The task
                    // sees only the ordinary sandbox-unavailable marker.
                    let _ = std::fs::write(&launch.failure, b"sandbox_unavailable");
                    if std::env::var_os("AFT_MXC_LAUNCHER_DEBUG").is_some() {
                        eprintln!("{error}");
                    }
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
        let _memory = self.memory_mib.map(memory::join).transpose()?;
        let mut options = dev::SpawnExtendedJsonOptions::default();
        options.stdio = SpawnStdio::Inherit;
        let mut process =
            dev::spawn_with_extended_options_json(&serde_json::to_string(&self.request)?, options)?;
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
        std::fs::write(&self.exit, code.to_string())?;
        Ok(code)
    }
}
