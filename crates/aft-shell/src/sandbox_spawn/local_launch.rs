use super::*;

#[cfg(unix)]
#[derive(Clone, serde::Serialize, serde::Deserialize)]
enum SavedSpawnPolicy {
    Unsandboxed,
    Host {
        shell_path: PathBuf,
    },
    Launcher {
        profile: SandboxProfile,
        launcher_path: PathBuf,
        #[cfg(target_os = "linux")]
        #[serde(default)]
        launcher_identity: Option<super::launcher_image::LauncherIdentity>,
        /// Whether the saved launcher knows `--report-file`. Snapshots from
        /// before that option lack this field.
        #[serde(default)]
        report_file: bool,
    },
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct RecordedProbePlan(SavedSpawnPolicy);

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl RecordedProbePlan {
    pub(crate) fn for_sign_in(plan: &SpawnPlan) -> Option<Self> {
        let policy = match plan.policy() {
            SpawnPlan::Unsandboxed => SavedSpawnPolicy::Unsandboxed,
            SpawnPlan::Host { shell_path, .. } => SavedSpawnPolicy::Host {
                shell_path: shell_path.clone(),
            },
            SpawnPlan::Launcher {
                profile,
                launcher_path,
                ..
            } => SavedSpawnPolicy::Launcher {
                profile: profile.clone(),
                launcher_path: launcher_path.clone(),
                #[cfg(target_os = "linux")]
                launcher_identity: Some(super::launcher_image::LauncherIdentity::capture(
                    launcher_path,
                )?),
                report_file: true,
            },
            _ => return None,
        };
        Some(Self(policy))
    }

    pub(crate) fn sign_in_plan(self) -> Option<SpawnPlan> {
        #[cfg(target_os = "linux")]
        if let SavedSpawnPolicy::Launcher {
            launcher_path,
            launcher_identity,
            ..
        } = &self.0
        {
            super::launcher_image::LauncherIdentity::validate_saved(
                launcher_identity.clone(),
                launcher_path,
            )
            .ok()?;
        }
        match self.0 {
            SavedSpawnPolicy::Unsandboxed => Some(SpawnPlan::Unsandboxed),
            SavedSpawnPolicy::Host { shell_path } => Some(SpawnPlan::Host {
                shell_path,
                environment: ChildEnvironment::new(),
            }),
            SavedSpawnPolicy::Launcher {
                profile,
                launcher_path,
                ..
            } => Some(SpawnPlan::Launcher {
                profile,
                launcher_path,
                task_launcher: None,
                #[cfg(any(test, feature = "test-support"))]
                test_trust_anchor: None,
            }),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn recovered_environment(
    task: &crate::bash_background::persistence::ResolvedTask,
) -> Option<HashMap<String, String>> {
    use crate::bash_background::persistence::{open_control_file, ENVIRONMENT_FILE};
    let mut file = open_control_file(task, ENVIRONMENT_FILE).ok()?;
    let bytes = read_held_payload(&mut file).ok()?;
    decode_environment(&bytes)
        .ok()?
        .into_iter()
        .map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// How to call the saved launcher, which can be older than this program.
#[cfg(unix)]
fn wire_mode(policy: &SavedSpawnPolicy) -> LauncherWireMode {
    match policy {
        SavedSpawnPolicy::Launcher {
            report_file: false, ..
        } => LauncherWireMode::WithoutReportFile,
        _ => LauncherWireMode::Current,
    }
}

/// Private recovery data, never serialized into agent-readable task metadata.
/// The environment is exactly the one already in the verified private payload;
/// short-lived authorization tokens and daemon credentials are added only in
/// memory, not stored in the snapshot.
#[cfg(unix)]
#[derive(serde::Serialize, serde::Deserialize)]
struct SavedLocalLaunch {
    policy: SavedSpawnPolicy,
    root: PathBuf,
    cwd: PathBuf,
    principal: AuthenticatedPrincipal,
    shell_path: PathBuf,
    environment: Vec<(OsString, OsString)>,
    command: Vec<u8>,
    payload_digest: [u8; 32],
    linux_scope: bool,
    #[serde(default = "default_scope_max_runtime_secs")]
    linux_scope_max_runtime_secs: u64,
    // Snapshots without a stored ceiling represent originally uncapped launches.
    #[serde(default)]
    memory_limit_mib: Option<u64>,
    #[serde(default = "default_give_way")]
    give_way: bool,
}

#[cfg(unix)]
pub(crate) const REMOTE_LOCAL_LAUNCH: &str = "remote-local-launch";

#[cfg(unix)]
const SNAPSHOT_DIGEST_MISMATCH: &str = "local fallback snapshot digest mismatch";

#[cfg(unix)]
fn default_scope_max_runtime_secs() -> u64 {
    crate::config::DEFAULT_LINUX_SCOPE_MAX_RUNTIME_SECS
}

#[cfg(unix)]
fn default_give_way() -> bool {
    true
}

#[cfg(unix)]
pub(crate) fn save_local_launch(
    plan: &SpawnPlan,
    root: &Path,
    cwd: &Path,
    principal: &AuthenticatedPrincipal,
    shell: &Path,
    linux_scope: bool,
    memory_limit_mib: Option<u64>,
    linux_scope_max_runtime_secs: u64,
    give_way: bool,
) -> Result<String, String> {
    let prepared = plan
        .prepared_task()
        .ok_or("local fallback payload absent")?;
    let policy = match plan.policy() {
        SpawnPlan::Unsandboxed => SavedSpawnPolicy::Unsandboxed,
        SpawnPlan::Unenforced { .. } => {
            return Err("an unenforced Windows plan cannot be saved on Unix".into());
        }
        SpawnPlan::Host { shell_path, .. } => SavedSpawnPolicy::Host {
            shell_path: shell_path.clone(),
        },
        SpawnPlan::Launcher {
            profile,
            launcher_path,
            ..
        } => SavedSpawnPolicy::Launcher {
            profile: profile.clone(),
            launcher_path: launcher_path.clone(),
            #[cfg(target_os = "linux")]
            launcher_identity: Some(
                super::launcher_image::LauncherIdentity::capture(launcher_path)
                    .ok_or(SNAPSHOT_DIGEST_MISMATCH)?,
            ),
            report_file: true,
        },
        _ => return Err("refused local launch cannot be saved".into()),
    };
    let snapshot = SavedLocalLaunch {
        policy,
        root: root.into(),
        cwd: cwd.into(),
        principal: principal.clone(),
        shell_path: plan.host_shell_path().unwrap_or(shell).into(),
        environment: prepared
            .environment()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        command: prepared.0.command_bytes.as_ref().clone(),
        payload_digest: *prepared.0.digest.as_bytes(),
        linux_scope,
        memory_limit_mib,
        linux_scope_max_runtime_secs,
        give_way,
    };
    let bytes = serde_json::to_vec(&snapshot).map_err(|e| e.to_string())?;
    let mut file = crate::bash_background::persistence::create_control_file(
        &prepared.0.dirs,
        REMOTE_LOCAL_LAUNCH,
        &bytes,
    )
    .map_err(|e| e.to_string())?;
    use std::io::Write;
    file.flush().map_err(|e| e.to_string())?;
    aft_store::sync::sync_all(
        &file,
        &prepared.0.dirs.control.path().join(REMOTE_LOCAL_LAUNCH),
    )
    .map_err(|e| e.to_string())?;
    let mut hash = blake3::Hasher::new();
    hash.update(prepared.0.paths.task_id.as_bytes());
    hash.update(&bytes);
    Ok(hash.finalize().to_hex().to_string())
}

/// Reopen the frozen launch policy and verify the original payload. A missing
/// or changed snapshot refuses recovery; current configuration is never used.
#[cfg(unix)]
pub(crate) fn restore_local_launch(
    task: &crate::bash_background::persistence::ResolvedTask,
    expected: &str,
) -> Result<
    (
        SpawnPlan,
        PathBuf,
        HashMap<String, String>,
        bool,
        Option<u64>,
        u64,
    ),
    String,
> {
    let mut file =
        crate::bash_background::persistence::open_control_file(task, REMOTE_LOCAL_LAUNCH)
            .map_err(|e| e.to_string())?;
    let bytes = read_held_payload(&mut file)?;
    let mut hash = blake3::Hasher::new();
    hash.update(task.paths.task_id.as_bytes());
    hash.update(&bytes);
    if hash.finalize().to_hex().as_str() != expected {
        return Err(SNAPSHOT_DIGEST_MISMATCH.into());
    }
    let json = std::str::from_utf8(&bytes).map_err(|e| e.to_string())?;
    let (snapshot, wire_mode): (SavedLocalLaunch, _) = match serde_json::from_str(json) {
        Ok(snapshot) => {
            let snapshot: SavedLocalLaunch = snapshot;
            let wire_mode = wire_mode(&snapshot.policy);
            (snapshot, wire_mode)
        }
        Err(_) => {
            // The compatibility decoder only translates the saved launcher's `relaxed`
            // mode. The retained launcher still needs that spelling on its command line.
            let snapshot = aft_base::config::persisted_sandbox::decode(
                json,
                &[&["policy", "Launcher", "profile", "mode"]],
            )
            .map_err(|e| e.to_string())?;
            (snapshot, LauncherWireMode::LegacyRelaxed)
        }
    };
    let environment: ChildEnvironment = snapshot.environment.into_iter().collect();
    let plan = match snapshot.policy {
        SavedSpawnPolicy::Unsandboxed => SpawnPlan::Unsandboxed,
        SavedSpawnPolicy::Host { shell_path } => SpawnPlan::Host {
            shell_path,
            environment: environment.clone(),
        },
        #[cfg(target_os = "linux")]
        SavedSpawnPolicy::Launcher {
            profile,
            launcher_path,
            launcher_identity,
            ..
        } => {
            super::launcher_image::LauncherIdentity::validate_saved(
                launcher_identity,
                &launcher_path,
            )
            .map_err(|reason| {
                log::warn!(
                    "refusing Linux local fallback for {}: {reason}",
                    task.paths.task_id
                );
                format!("local fallback launcher validation failed: {reason}")
            })?;
            SpawnPlan::Launcher {
                profile,
                launcher_path,
                task_launcher: None,
                #[cfg(any(test, feature = "test-support"))]
                test_trust_anchor: None,
            }
        }
        #[cfg(not(target_os = "linux"))]
        SavedSpawnPolicy::Launcher {
            profile,
            launcher_path,
            ..
        } => SpawnPlan::Launcher {
            profile,
            launcher_path,
            task_launcher: None,
            #[cfg(any(test, feature = "test-support"))]
            test_trust_anchor: None,
        },
    };
    let mut prepared = verify_payload(
        crate::bash_background::persistence::ResolvedTask {
            paths: task.paths.clone(),
            dirs: task.dirs.clone(),
        },
        &snapshot.command,
        b"",
        &snapshot.root,
        &snapshot.cwd,
        &snapshot.principal,
        &snapshot.shell_path,
        &environment,
        Some(blake3::Hash::from_bytes(snapshot.payload_digest)),
        false,
    )?;
    prepared.1 = wire_mode;
    let mut env = environment
        .into_iter()
        .map(|(k, v)| {
            Ok((
                k.into_string()
                    .map_err(|_| "non-Unicode fallback environment key")?,
                v.into_string()
                    .map_err(|_| "non-Unicode fallback environment value")?,
            ))
        })
        .collect::<Result<HashMap<_, _>, String>>()?;
    crate::give_way::set_requested(&mut env, snapshot.give_way);
    Ok((
        plan.with_prepared_task(prepared),
        snapshot.shell_path,
        env,
        snapshot.linux_scope,
        snapshot.memory_limit_mib,
        snapshot.linux_scope_max_runtime_secs,
    ))
}

#[cfg(all(test, target_os = "linux"))]
#[path = "local_launch_pin_tests.rs"]
mod pin_tests;

#[cfg(all(test, unix))]
#[path = "local_launch_tests.rs"]
mod tests;
