//! Discover an installed Git's helper directory without inheriting shell input.

use crate::local_secret::trusted_binary::TrustedBinary;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

type Identity = (PathBuf, u64, u128, Option<String>);
type Cache = Mutex<HashMap<Identity, Option<PathBuf>>>;

pub(crate) fn exec_path(
    git: &TrustedBinary,
    plan: &crate::sandbox_spawn::SpawnPlan,
) -> Option<PathBuf> {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let identity = git.identity();
    let key = (
        git.path().to_owned(),
        identity.device,
        identity.inode as u128,
        plan.changed_files_read_profile()
            .map(serde_json::to_string)
            .transpose()
            .ok()?,
    );
    let mut cache = CACHE.get_or_init(Mutex::default).lock();
    cache.entry(key).or_insert_with(|| probe(git, plan)).clone()
}

fn probe(git: &TrustedBinary, plan: &crate::sandbox_spawn::SpawnPlan) -> Option<PathBuf> {
    use crate::process_spawn::CommandExt as _;
    use std::process::Stdio;
    #[cfg(unix)]
    let mut command = crate::sandbox_spawn::probe_command_for_plan(
        plan,
        git.path().as_os_str(),
        &["--exec-path".into()],
        git.path().parent()?,
        &HashMap::new(),
    )
    .ok()?;
    #[cfg(windows)]
    let mut command = {
        if !plan.local_secret_without_sandbox() {
            return None;
        }
        let mut command = std::process::Command::new(git.path());
        command.arg("--exec-path");
        command
    };
    command.env_clear().current_dir(git.path().parent()?);
    #[cfg(windows)]
    crate::format::isolate_in_process_group(&mut command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Reuse bounded pipe supervision, not a second process-group setup: the
    // Unix policy builder already starts a session before entering the sandbox.
    let output = crate::format::wait_with_deadline(
        command.spawn_locked().ok()?,
        "git --exec-path",
        Instant::now() + Duration::from_secs(2),
        || false,
    )
    .ok()?;
    if !output.status.success() || output.truncated {
        return None;
    }
    let text = output.stdout.trim_end_matches(['\r', '\n']);
    if text.is_empty() || text.contains(['\0', '\r', '\n']) {
        return None;
    }
    let path = PathBuf::from(text);
    path.is_absolute().then_some(path)
}
