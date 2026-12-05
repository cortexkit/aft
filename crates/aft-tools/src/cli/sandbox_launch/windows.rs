use super::{mxc_policy, print_json, SandboxLaunchError};
use aft::sandbox_profile::SandboxProfile;
use aft::sandbox_spawn::windows_mxc;
use serde::Deserialize;
use serde_json::json;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    profile: SandboxProfile,
    command_line: String,
    cwd: PathBuf,
    environment: Vec<String>,
    memory_mib: Option<u64>,
    cancel: PathBuf,
    exit: PathBuf,
    failure: PathBuf,
}

pub(super) fn run(args: Vec<OsString>) -> Result<(), SandboxLaunchError> {
    if args == ["--support"] {
        return print_json(support_status());
    }
    if args != ["--mxc-stdin"] {
        return Err(unavailable());
    }
    let launch: Launch = serde_json::from_reader(io::stdin().lock()).map_err(|_| unavailable())?;
    match launch.start() {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            let _ = std::fs::write(&launch.failure, b"sandbox_unavailable");
            let _ = std::fs::write(&launch.exit, b"78");
            aft::slog_warn!("MXC launcher setup failed: {error}");
            Err(unavailable())
        }
    }
}

fn unavailable() -> SandboxLaunchError {
    SandboxLaunchError::unavailable(windows_mxc::PLACEHOLDER)
}

fn support_status() -> serde_json::Value {
    let support = windows_mxc::support();
    json!({
        "platform": "windows",
        "supported": support.available(),
        "backend": support.available().then_some("mxc-processcontainer"),
        "reason_code": support.reason(),
        "reason": support.reason().map(|_| windows_mxc::PLACEHOLDER),
        "unenforced": ["private_lan_egress_unavailable"],
    })
}

impl Launch {
    fn start(&self) -> Result<i32, Box<dyn std::error::Error>> {
        let profile = self.profile.clone().canonicalize_for_launch()?;
        let mut request = mxc_policy::compile(&profile, mxc_policy::Egress::Allow)?
            .ok_or_else(|| io::Error::other("MXC needs an active sandbox level"))?;
        request["process"] = json!({
            "commandLine": self.command_line,
            "cwd": self.cwd,
            "env": self.environment,
            "inheritDefaultEnv": false,
        });
        let data = serde_json::to_vec(&json!({
            "protocol": 1,
            "request": request,
            "memory_mib": self.memory_mib,
            "cancel": self.cancel,
            "exit": self.exit,
            "failure": self.failure,
        }))?;
        let mut child = Command::new(windows_mxc::launcher_path()?)
            .arg("--launch")
            .stdin(Stdio::piped())
            .spawn()?;
        let wrote = child.stdin.take().expect("piped stdin").write_all(&data);
        if let Err(error) = wrote {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.into());
        }
        Ok(child.wait()?.code().unwrap_or(1))
    }
}
