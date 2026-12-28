use super::{mxc_policy, print_json, SandboxLaunchError};
use crate::process_spawn::CommandExt as _;
use aft::sandbox_spawn::windows_mxc;
use aft_db::sandbox_profile::SandboxProfile;
use serde::Deserialize;
use serde_json::json;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

mod filesystem;
mod system_access;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    profile: SandboxProfile,
    command_line: String,
    /// The command itself is the sandbox's first program, without the task
    /// child that otherwise starts it.
    first_program: bool,
    capture_pipes: bool,
    bash_start_marker: Option<String>,
    cwd: PathBuf,
    environment: Vec<String>,
    memory_mib: Option<u64>,
    call_capability: Option<String>,
    cancel: PathBuf,
    exit: PathBuf,
    failure: PathBuf,
}

pub(super) fn run(args: Vec<OsString>) -> Result<(), SandboxLaunchError> {
    if args == ["--support"] {
        return print_json(support_status());
    }
    if args == ["--host-stdin"] {
        return match aft::sandbox_spawn::windows_host::run_from_stdin() {
            Ok(code) => std::process::exit(code),
            Err(error) => {
                aft::slog_warn!("approved host shell setup failed: {error}");
                Err(SandboxLaunchError::unavailable(
                    aft::sandbox_spawn::sandbox_escape::UNAVAILABLE,
                ))
            }
        };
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
    SandboxLaunchError::unavailable(windows_mxc::START_FAILED)
}

fn support_status() -> serde_json::Value {
    let support = windows_mxc::support();
    let defaults = if support.available() {
        aft::config::SandboxRoles::default()
    } else {
        aft::config::SandboxRoles {
            head: aft::config::SandboxMode::Off,
            worker: aft::config::SandboxMode::Off,
        }
    };
    json!({
        "platform": "windows",
        "supported": support.available(),
        "backend": support.available().then_some("mxc-processcontainer"),
        "reason_code": support.reason(),
        "reason": support.message(),
        "defaults": defaults,
        "network": support.available().then_some(windows_mxc::NETWORK),
        "writes": support.available().then_some(windows_mxc::WRITES),
        "unenforced": ["private_lan_egress_unavailable", "operator_gh_fence_unenforced"],
    })
}

impl Launch {
    fn start(&self) -> Result<i32, Box<dyn std::error::Error>> {
        let launcher = windows_mxc::launcher_path()?.canonicalize()?;
        let mut profile = self.profile.clone();
        profile.data_policy.read_files.push(launcher.clone());
        let profile = profile.canonicalize_for_launch()?;
        let executable = aft_base::windows_path::normalize_windows_path(&launcher);
        let scratch = aft_base::windows_path::normalize_windows_path(&profile.temp_dir);
        let quote_path = |path: &std::path::Path| {
            path.to_str()
                .map(windows_mxc::quote_command_arg)
                .ok_or_else(|| io::Error::other("non-Unicode MXC bootstrap path"))
        };
        // Windows assigns container TEMP/TMP during process creation. Run the
        // bootstrap under the existing policy before it starts this command.
        let report = (!self.first_program)
            .then(|| scratch.join(format!(".aft-mxc-child-{}", std::process::id())));
        let command_line = if let Some(report) = &report {
            format!(
                "{} --task-child {} {} {}",
                quote_path(&executable)?,
                quote_path(&scratch)?,
                windows_mxc::quote_command_arg(&self.command_line),
                quote_path(report)?,
            )
        } else {
            self.command_line.clone()
        };
        let egress = mxc_policy::Egress::Allow;
        #[cfg(feature = "test-hooks")]
        let egress = if std::env::var_os("AFT_TEST_MXC_EGRESS_DENY").is_some() {
            mxc_policy::Egress::Deny
        } else {
            egress
        };
        let mut request = mxc_policy::compile(&profile, egress)?
            .ok_or_else(|| io::Error::other("MXC needs an active sandbox level"))?;
        mxc_policy::grant_call_capability(&mut request, self.call_capability.as_deref());
        filesystem::prepare(&mut request["filesystem"])?;
        // Compare the working directory by its resolved spelling, as the policy
        // paths are; the child still starts in the directory as spelled.
        let cwd = std::fs::canonicalize(&self.cwd)
            .map(|path| aft_base::windows_path::normalize_windows_path(&path))
            .unwrap_or_else(|_| self.cwd.clone());
        mxc_policy::open_denied_cwd_ancestors(
            &mut request["filesystem"],
            &cwd,
            &profile.writable_roots,
        )?;
        request["process"] = json!({
            "commandLine": command_line,
            "cwd": self.cwd,
            "env": self.environment,
            "inheritDefaultEnv": false,
        });
        // The task can snapshot its output as soon as the MXC child writes
        // its exit marker. Log the request before starting the child.
        #[cfg(feature = "test-hooks")]
        if std::env::var_os("AFT_MXC_LAUNCHER_DEBUG").is_some() {
            eprintln!("MXC filesystem request: {}", request["filesystem"]);
        }
        let mut payload = json!({
            "protocol": 1,
            "request": request,
            "capture_pipes": self.capture_pipes,
            "memory_mib": self.memory_mib,
            "cancel": self.cancel,
            "exit": self.exit,
            "failure": self.failure,
        });
        if let Some(marker) = &self.bash_start_marker {
            payload["bash_start_marker"] = json!(marker);
        }
        if let Some(path) = &report {
            payload["task_child_report"] = json!(path);
        }
        let data = serde_json::to_vec(&payload)?;
        let mut child = Command::new(launcher)
            .arg("--launch")
            .stdin(Stdio::piped())
            .spawn_locked()?;
        let wrote = child.stdin.take().expect("piped stdin").write_all(&data);
        if let Err(error) = wrote {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error.into());
        }
        let code = child.wait()?.code().unwrap_or(1);
        if code == super::SANDBOX_UNAVAILABLE_EXIT_CODE
            && std::fs::File::open(&self.failure)
                .ok()
                .and_then(aft::sandbox_spawn::start_failure::read_start_failure_marker)
                .is_some()
        {
            eprintln!("{}", windows_mxc::START_FAILED);
        }
        Ok(code)
    }
}
