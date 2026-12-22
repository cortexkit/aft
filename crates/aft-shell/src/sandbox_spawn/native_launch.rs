use std::path::Path;

use super::{
    build_native_profile, cleanup_task_temp_dir, native_launcher_path, AuthenticatedPrincipal,
    SandboxHost, SandboxMode, SandboxTaskKind, SpawnPlan,
};
use crate::bash_background::profile_steps::{enter_profile_step, ProfileStep, ProfileStepScope};
use crate::pinned_executable::{self, TaskImageStep};

pub(super) fn resolve_native_launch(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    task_bundle_dir: &Path,
    task_kind: SandboxTaskKind,
    mode: SandboxMode,
    setup_refusal: impl Fn(String) -> SpawnPlan,
) -> SpawnPlan {
    let _steps = ProfileStepScope::enter();
    let note_image_step = |step| {
        enter_profile_step(match step {
            TaskImageStep::PinCheck => ProfileStep::PinCheck,
            TaskImageStep::PinRepairWait => ProfileStep::PinRepairWait,
            TaskImageStep::PinRepair => ProfileStep::PinRepair,
            TaskImageStep::Retain => ProfileStep::TaskImage,
        });
    };
    let resolved = pinned_executable::with_task_image_observed(
        task_bundle_dir,
        note_image_step,
        || {
            let profile = match build_native_profile(ctx, principal, task_bundle_dir, mode) {
                Ok(profile) => profile,
                Err(error) => return setup_refusal(error),
            };
            enter_profile_step(ProfileStep::Launcher);
            let launcher_path = match native_launcher_path(ctx) {
                Ok(path) => path,
                Err(error) => {
                    let _ = cleanup_task_temp_dir(&profile.temp_dir);
                    return setup_refusal(format!("failed to locate the aft executable: {error}"));
                }
            };
            enter_profile_step(ProfileStep::Log);
            crate::slog_info!(
            "sandbox profile apply: tier=native task_kind={task_kind:?} writable_roots={} read_deny={}",
            profile.writable_roots.len(),
            profile.read_deny.len()
        );
            crate::slog_debug!(
            "sandbox profile paths: tier=native writable_roots={:?} write_deny_nested={:?} read_deny={:?} socket_deny={:?} cache_roots={:?} temp_dir={:?}",
            profile.writable_roots,
            profile.write_deny_nested,
            profile.read_deny,
            profile.socket_deny,
            profile.cache_roots,
            profile.temp_dir
        );
            SpawnPlan::Launcher {
                profile,
                launcher_path,
                task_launcher: cfg!(target_os = "linux")
                    .then(|| pinned_executable::task_executable(task_bundle_dir)),
                #[cfg(any(test, feature = "test-support"))]
                test_trust_anchor: None,
            }
        },
    );
    match resolved {
        Ok(plan) => plan,
        Err(error) => setup_refusal(format!(
            "failed to retain the startup executable for the task: {error}"
        )),
    }
}
