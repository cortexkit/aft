//! Discover an installed Git's helper directory without inheriting shell input.

use crate::local_secret::trusted_binary::TrustedBinary;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

type Identity = (PathBuf, u64, u128, Option<String>, Option<OsString>);
type Cache = Mutex<HashMap<Identity, (Option<PathBuf>, Instant)>>;

pub(crate) struct Limits {
    /// The first start of a program inside the sandbox can take seconds on a
    /// busy Mac, and without an answer every sign-in through this Git is refused.
    pub probe: Duration,
    /// A Git that hangs must not delay each command, but a slow start must not
    /// close sign-ins until AFT restarts either.
    pub retry_failure_after: Duration,
}

const LIMITS: Limits = Limits {
    probe: Duration::from_secs(10),
    retry_failure_after: Duration::from_secs(60),
};

pub(crate) fn exec_path(
    git: &TrustedBinary,
    plan: &crate::sandbox_spawn::SpawnPlan,
    developer_dir: Option<&OsStr>,
) -> Option<PathBuf> {
    exec_path_within(git, plan, developer_dir, &LIMITS)
}

pub(crate) fn exec_path_within(
    git: &TrustedBinary,
    plan: &crate::sandbox_spawn::SpawnPlan,
    developer_dir: Option<&OsStr>,
    limits: &Limits,
) -> Option<PathBuf> {
    let mut selected = developer_dir.map(OsStr::to_owned);
    if cfg!(target_os = "macos") && git.path() == Path::new("/usr/bin/git") && selected.is_none() {
        // This stub starts the Git of the tools folder that `xcode-select` chose,
        // which can change without replacing the stub.
        let Ok(folder) = std::fs::read_link("/var/db/xcode_select_link") else {
            return probe(git, plan, None, limits.probe);
        };
        selected = Some(folder.into_os_string());
    }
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
        selected,
    );
    let mut cache = CACHE.get_or_init(Mutex::default).lock();
    if let Some((path, asked)) = cache.get(&key) {
        if path.is_some() || asked.elapsed() < limits.retry_failure_after {
            return path.clone();
        }
    }
    let path = probe(git, plan, developer_dir, limits.probe);
    cache.insert(key, (path.clone(), Instant::now()));
    path
}

fn probe(
    git: &TrustedBinary,
    plan: &crate::sandbox_spawn::SpawnPlan,
    developer_dir: Option<&OsStr>,
    limit: Duration,
) -> Option<PathBuf> {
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
    if let Some(developer_dir) = developer_dir {
        // Only the in-sandbox caller probe follows the command's Xcode selection.
        command.env("DEVELOPER_DIR", developer_dir);
    }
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
        Instant::now() + limit,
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
