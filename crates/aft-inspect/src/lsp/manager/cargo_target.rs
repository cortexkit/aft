use super::{Duration, HashMap, Instant, Path, PathBuf};
use crate::lsp::server_start::{confined_lookup, ServerSandbox};

pub(super) fn rust_cargo_target_directory(
    root: &Path,
    env: &HashMap<String, String>,
    sandbox: Option<&dyn ServerSandbox>,
) -> Result<PathBuf, String> {
    let binary = env
        .get("CARGO")
        .cloned()
        .or_else(|| std::env::var("CARGO").ok())
        .unwrap_or_else(|| "cargo".into());
    let args = [
        "metadata",
        "--offline",
        "--no-deps",
        "--format-version=1",
        "--locked",
    ]
    .map(String::from);
    let (mut command, _lease) =
        match confined_lookup(sandbox, std::ffi::OsStr::new(&binary), &args, env)? {
            Some(launch) => (launch.command, Some(launch.lease)),
            None => {
                let mut command = crate::effective_path::new_command(&binary)
                    .envs(env)
                    .build();
                command.args(&args);
                (command, None)
            }
        };
    command
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    crate::format::isolate_in_process_group(&mut command);
    let deadline = Instant::now() + Duration::from_secs(2);
    let child = crate::process_spawn::CommandExt::spawn_locked(&mut command)
        .map_err(|error| error.to_string())?;
    let output = crate::format::wait_with_deadline(child, "cargo metadata", deadline, || false)
        .map_err(|error| error.to_string())?;
    if !output.status.success() || output.truncated {
        return Err(format!(
            "cargo metadata exited {} or exceeded output limit",
            output.status
        ));
    }
    let metadata: serde_json::Value =
        serde_json::from_str(&output.stdout).map_err(|error| error.to_string())?;
    let target = metadata["target_directory"]
        .as_str()
        .ok_or_else(|| "cargo metadata omitted target_directory".to_string())?;
    Ok(PathBuf::from(target))
}
