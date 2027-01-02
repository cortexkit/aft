//! PATH shims for commands looked up by scripts running in worker shells.

#[cfg(unix)]
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::exec_remote::types::{Platform, RunRequest};
#[cfg(unix)]
use crate::sandbox_spawn::SpawnPlan;

const PROGRAMS: [&str; 2] = ["yes", "stress"];
#[cfg(unix)]
pub(super) const PATH_MARKER: &str = "AFT_WORKER_SHIMS_DIR";
const REFUSAL: &str = "is refused in worker shells: synthetic CPU load is not allowed. Prove timing with a paused clock or an awaited event instead.";

fn script(program: &str) -> String {
    format!("#!/bin/sh\nprintf '%s\\n' '{program} {REFUSAL}' >&2\nexit 1\n")
}

#[derive(Clone)]
pub(crate) struct Shims(PathBuf);

#[cfg(unix)]
pub(crate) fn install(storage_root: &Path) -> Result<Shims, String> {
    // Keep the worker entries out of gh's shared PATH directory. Use the
    // stable storage path rather than one tied to a particular AFT executable.
    let dir = storage_root.join(super::SHIMS_DIR_NAME).join("worker");
    for program in PROGRAMS {
        super::write_hook_if_changed(&dir.join(program), script(program).as_bytes())?;
    }
    let dir = dir
        .canonicalize()
        .map_err(|error| format!("failed to resolve worker shims {}: {error}", dir.display()))?;
    Ok(Shims(dir))
}

impl Shims {
    /// For a worker's build jobs alone. The job makes its own scripts, and
    /// commands of this computer get none, because Windows has no such program.
    #[cfg(windows)]
    pub(crate) fn for_remote_jobs() -> Self {
        Self(PathBuf::new())
    }

    #[cfg(unix)]
    pub(super) fn path(&self) -> &Path {
        &self.0
    }

    #[cfg(unix)]
    pub(crate) fn prepend_path(
        &self,
        environment: &mut HashMap<String, String>,
    ) -> Result<(), String> {
        // A script using an absolute path (for example /usr/bin/yes) bypasses
        // PATH lookup. The separate shell guard still checks literal commands.
        let inherited = environment
            .get("PATH")
            .map(OsStr::new)
            .unwrap_or_else(|| crate::effective_path::effective_path());
        let entries = std::iter::once(self.0.clone())
            .chain(std::env::split_paths(inherited).filter(|entry| entry != &self.0));
        let path = std::env::join_paths(entries)
            .map_err(|error| format!("failed to construct worker child PATH: {error}"))?;
        environment.insert("PATH".into(), path.to_string_lossy().into_owned());
        environment.insert(PATH_MARKER.into(), self.0.to_string_lossy().into_owned());
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn grant_execution(&self, plan: &mut SpawnPlan) -> Result<(), String> {
        // Grant only the two generated executables, not the rest of AFT's
        // private storage. The worker must not be able to replace them.
        grant_files(&self.0, &PROGRAMS.map(|program| self.0.join(program)), plan)
    }
}

/// Lets a sandboxed command read `files` in `dir`, a folder in AFT's private
/// storage, and change nothing there.
#[cfg(unix)]
pub(super) fn grant_files(
    dir: &Path,
    files: &[PathBuf],
    plan: &mut SpawnPlan,
) -> Result<(), String> {
    if let SpawnPlan::Launcher { profile, .. } = plan {
        #[cfg(target_os = "linux")]
        match profile.mode {
            crate::config::SandboxMode::Strict => {
                crate::sandbox_spawn::add_linux_payload_read_grants(profile, files)?;
            }
            crate::config::SandboxMode::Standard => {
                profile.data_policy.read_files.extend_from_slice(files)
            }
            // Credentials leaves the storage directory readable, so the
            // files do not need an exception there.
            _ => {}
        }
        #[cfg(target_os = "macos")]
        profile.data_policy.read_files.extend_from_slice(files);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = files;
        profile.write_deny.push(dir.to_path_buf());
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn is_refusal_shim(name: &str, path: &Path) -> bool {
    PROGRAMS.contains(&name)
        && std::fs::metadata(path).is_ok_and(|meta| name_matches_regular(&meta))
        && std::fs::read(path).is_ok_and(|bytes| bytes == script(name).as_bytes())
}

#[cfg(unix)]
fn name_matches_regular(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_file() && meta.nlink() == 1 && meta.len() < 1024 && meta.mode() & 0o777 == 0o700
}

fn without_shim_path(path: &OsStr, dir: &Path) -> Result<OsString, std::env::JoinPathsError> {
    std::env::join_paths(std::env::split_paths(path).filter(|entry| entry != dir))
}

#[cfg(target_os = "macos")]
pub(crate) fn add_task_mktemp_path(
    environment: &mut crate::sandbox_spawn::ChildEnvironment,
    temp_dir: &Path,
) {
    let bin = temp_dir.join(".worker-bin");
    if !bin.join("mktemp").is_file() {
        return;
    }
    let mut entries = environment
        .get(OsStr::new("PATH"))
        .map(|path| std::env::split_paths(path).collect::<Vec<_>>())
        .unwrap_or_default();
    // Keep the rm guard and the wrappers that refuse yes and stress ahead of mktemp.
    let guarded = entries
        .first()
        .is_some_and(|entry| crate::rm_guard::inherited_guard(entry));
    let refusal_first = entries.get(usize::from(guarded)).is_some_and(|entry| {
        environment
            .get(OsStr::new(PATH_MARKER))
            .map(OsString::as_os_str)
            == Some(entry.as_os_str())
    });
    entries.insert(usize::from(guarded) + usize::from(refusal_first), bin);
    if let Ok(path) = std::env::join_paths(entries) {
        environment.insert("PATH".into(), path);
    }
}

#[cfg(unix)]
pub(super) fn scrub_inherited_path() {
    // When a worker starts a new AFT daemon, remove the inherited shims so
    // shells launched for primary sessions in that daemon do not get them.
    if let Some(dir) = std::env::var_os(PATH_MARKER) {
        if let Some(path) = std::env::var_os("PATH") {
            if let Ok(path) = without_shim_path(&path, Path::new(&dir)) {
                std::env::set_var("PATH", path);
            }
        }
        std::env::remove_var(PATH_MARKER);
    }
}

pub(crate) fn remote_request(mut request: RunRequest, shims: Option<&Shims>) -> RunRequest {
    if let Some(shims) = shims {
        if let Some(path) = request.env.get_mut("PATH") {
            if let Ok(cleaned) = without_shim_path(OsStr::new(path), &shims.0) {
                *path = cleaned.to_string_lossy().into_owned();
            }
        }
        // Windows does not have a native `yes` to intercept. Do not alter the
        // command sent to its runner (or the command stored for local fallback).
        if request.platform != Some(Platform::Windows) {
            request.command = wrap_remote_command(&request.command);
        }
    }
    request
}

fn wrap_remote_command(command: &str) -> String {
    // The runner owns PATH and TMPDIR; bootstrap the same scripts in the
    // remote job's scratch instead of forwarding a path from the caller.
    let mut wrapped = String::from(
        "_aft_worker_shims=$(mktemp -d \"${TMPDIR:-/tmp}/aft-worker-shims.XXXXXXXX\") || exit 125\n",
    );
    for program in PROGRAMS {
        wrapped.push_str(&format!(
            "cat >\"$_aft_worker_shims/{program}\" <<'AFT_WORKER_SHIM' || exit 125\n{}AFT_WORKER_SHIM\n",
            script(program)
        ));
    }
    wrapped.push_str(
        "chmod u+x \"$_aft_worker_shims/yes\" \"$_aft_worker_shims/stress\" || exit 125\n\
         export PATH=\"$_aft_worker_shims${PATH:+:$PATH}\"\n\
         unset _aft_worker_shims\n",
    );
    wrapped.push_str(command);
    wrapped
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn worker_shell_shims_stay_first_when_the_task_adds_its_mktemp_helper() {
        use super::*;

        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join(".worker-bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("mktemp"), "").unwrap();
        let shims = PathBuf::from("/storage/shims/worker");
        let mut child = crate::sandbox_spawn::ChildEnvironment::from([
            (PATH_MARKER.into(), shims.clone().into_os_string()),
            (
                "PATH".into(),
                std::env::join_paths([shims.as_path(), Path::new("/usr/bin")]).unwrap(),
            ),
        ]);
        add_task_mktemp_path(&mut child, temp.path());
        assert_eq!(
            std::env::split_paths(&child[OsStr::new("PATH")]).collect::<Vec<_>>(),
            [shims, bin, PathBuf::from("/usr/bin")],
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use crate::{
        config::SandboxMode,
        sandbox_profile::{LinuxMountPolicy, SandboxProfile},
    };

    #[test]
    fn standard_worker_shims_get_exact_grants_with_a_pinned_image() {
        let dir = tempfile::tempdir().unwrap();
        let storage = dir.path().join("store");
        let task = dir.path().join("task");
        let image = task.join("startup-image/aft");
        let pinned_shims = image.with_file_name("shims");
        std::fs::create_dir_all(&pinned_shims).unwrap();
        let shims = install(&storage).unwrap();
        let mut profile = SandboxProfile::build(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            task,
        )
        .unwrap();
        profile.mode = SandboxMode::Standard;
        profile.worker_jail = true;
        profile.data_policy.deny.push(storage);
        profile.data_policy.read_allow.push(pinned_shims.clone());
        profile.linux_mounts = Some(LinuxMountPolicy {
            task_executable_alias: Some(image.clone()),
            ..Default::default()
        });
        let mut plan = SpawnPlan::launcher_for_test(profile, image);
        shims.grant_execution(&mut plan).unwrap();
        let SpawnPlan::Launcher { profile, .. } = plan else {
            unreachable!()
        };
        assert_eq!(
            profile.data_policy.read_files,
            PROGRAMS.map(|name| shims.0.join(name))
        );
        assert_eq!(profile.data_policy.read_allow, [pinned_shims]);
        assert!(profile.write_deny.contains(&shims.0));
    }
}
