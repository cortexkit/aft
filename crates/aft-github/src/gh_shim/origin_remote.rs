use super::Path;
use crate::process_spawn::CommandExt as _;

pub(super) fn origin_remote(cwd: &Path) -> Option<String> {
    if !crate::developer_tools::git_usable() {
        return None;
    }
    let output = crate::effective_path::new_command("git")
        .build()
        .current_dir(cwd)
        .args(["remote", "get-url", "origin"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output_locked()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
        .map(|remote| remote.trim().to_string())
        .filter(|remote| !remote.is_empty())
}
